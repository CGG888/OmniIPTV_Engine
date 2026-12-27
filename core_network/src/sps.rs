//! Native SPS parsing for stream quality detection.
//!
//! The engine never had a resolution probe: quality tags came from the operator
//! portal attributes or from an M3U `tag=` attribute. This module parses the
//! H.264 / HEVC sequence parameter set directly, so a source's real
//! width/height (and frame rate when the VUI carries timing info) can be read
//! from the stream itself — no `ffprobe` binary required (the router has none
//! and its overlay has no room for one).
//!
//! Scope is deliberately narrow: only what a quality tag needs. HEVC frame rate
//! is not parsed (the `st_ref_pic_set` chain before the VUI is long and easy to
//! get wrong); the probe falls back to PTS deltas for that case.

/// What a parsed SPS tells us about the video stream.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    /// `"h264"` or `"hevc"`.
    pub codec: &'static str,
    pub width: u32,
    pub height: u32,
    /// Frames per second from the VUI timing info, when present.
    pub fps: Option<f64>,
}

/// Smallest/largest dimensions accepted from a parsed SPS. Real IPTV video is
/// at least 160x120 (usually 352x288 SD and up); mis-parsed garbage such as
/// 12x8, 1x5, 32x416 or 112x16 is rejected before it can become a label.
pub const MIN_PLAUSIBLE_WIDTH: u32 = 160;
pub const MIN_PLAUSIBLE_HEIGHT: u32 = 120;
pub const MAX_PLAUSIBLE_WIDTH: u32 = 8192;
pub const MAX_PLAUSIBLE_HEIGHT: u32 = 4320;

/// Plausibility gate for a parsed resolution (quality-probe guardrail).
pub fn is_plausible_dimensions(width: u32, height: u32) -> bool {
    (MIN_PLAUSIBLE_WIDTH..=MAX_PLAUSIBLE_WIDTH).contains(&width)
        && (MIN_PLAUSIBLE_HEIGHT..=MAX_PLAUSIBLE_HEIGHT).contains(&height)
}

/// Quality class derived from the parsed resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityClass {
    Uhd,
    Hd,
    Sd,
}

impl QualityClass {
    /// Label used by the engine's quality tag (`UHD` / `HD` / `SD`).
    pub fn label(self) -> &'static str {
        match self {
            QualityClass::Uhd => "UHD",
            QualityClass::Hd => "HD",
            QualityClass::Sd => "SD",
        }
    }

    /// Classify by pixel count: 4K-ish → UHD, ≥720 lines → HD, else SD.
    pub fn from_size(width: u32, height: u32) -> QualityClass {
        let lines = height.max(width.min(height));
        if lines >= 2000 || width >= 3000 {
            QualityClass::Uhd
        } else if lines >= 700 {
            QualityClass::Hd
        } else {
            QualityClass::Sd
        }
    }
}

impl VideoInfo {
    pub fn quality(&self) -> QualityClass {
        QualityClass::from_size(self.width, self.height)
    }

    pub fn is_plausible(&self) -> bool {
        is_plausible_dimensions(self.width, self.height)
    }
}

/// Bit reader over an RBSP (start-code emulation prevention already removed).
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = self.pos / 8;
        if byte >= self.data.len() {
            return None;
        }
        let shift = 7 - (self.pos % 8);
        self.pos += 1;
        Some(((self.data[byte] >> shift) & 1) as u32)
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }

    /// Unsigned Exp-Golomb.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        loop {
            match self.bit()? {
                0 => zeros += 1,
                _ => break,
            }
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let rest = self.bits(zeros)?;
        Some(((1u32 << zeros) - 1) + rest)
    }

    /// Signed Exp-Golomb.
    fn se(&mut self) -> Option<i32> {
        let v = self.ue()? as i32;
        Some(if v % 2 == 0 { -(v / 2) } else { (v + 1) / 2 })
    }

    fn skip(&mut self, n: u32) -> Option<()> {
        for _ in 0..n {
            self.bit()?;
        }
        Some(())
    }
}

/// Remove start-code emulation prevention bytes (`00 00 03` → `00 00`).
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0usize;
    for &b in nal {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

/// H.264 scaling list (`seq_scaling_list_present_flag` set).
fn skip_scaling_list(r: &mut BitReader<'_>, size: u32) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = r.se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
}

/// Parse an H.264 SPS NAL (payload **without** the Annex-B start code).
pub fn parse_h264_sps(nal: &[u8]) -> Option<VideoInfo> {
    if nal.len() < 4 || nal[0] & 0x1F != 7 {
        return None;
    }
    let rbsp = unescape(&nal[1..]);
    let mut r = BitReader::new(&rbsp);

    let profile_idc = r.bits(8)?;
    r.skip(8)?; // constraint flags + reserved
    r.skip(8)?; // level_idc
    r.ue()?; // seq_parameter_set_id

    let mut chroma_format_idc = 1u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.skip(1)?; // separate_colour_plane_flag
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.skip(1)?; // qpprime_y_zero_transform_bypass_flag
        let scaling_present = r.bit()?;
        if scaling_present == 1 {
            let lists = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..lists {
                if r.bit()? == 1 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    r.ue()?; // log2_max_frame_num_minus4
    let poc_type = r.ue()?;
    match poc_type {
        0 => {
            r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.skip(1)?; // delta_pic_order_always_zero_flag
            r.se()?; // offset_for_non_ref_pic
            r.se()?; // offset_for_top_to_bottom_field
            let n = r.ue()?;
            for _ in 0..n {
                r.se()?; // offset_for_ref_frame
            }
        }
        _ => {}
    }

    r.ue()?; // max_num_ref_frames
    r.skip(1)?; // gaps_in_frame_num_value_allowed_flag

    let width_mbs = r.ue()? + 1;
    let height_map_units = r.ue()? + 1;
    let frame_mbs_only = r.bit()?;
    if frame_mbs_only == 0 {
        r.skip(1)?; // mb_adaptive_frame_field_flag
    }
    r.skip(1)?; // direct_8x8_inference_flag

    let mut crop = [0u32; 4];
    if r.bit()? == 1 {
        for c in crop.iter_mut() {
            *c = r.ue()?;
        }
    }

    // Sub-width/sub-height depend on the chroma format.
    let (sub_w, sub_h) = match chroma_format_idc {
        0 => (1, 1),
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_unit_w = sub_w;
    let crop_unit_h = sub_h * (2 - frame_mbs_only);

    let width = width_mbs * 16 - crop_unit_w * (crop[0] + crop[1]);
    let height = (2 - frame_mbs_only) * height_map_units * 16 - crop_unit_h * (crop[2] + crop[3]);
    if width == 0 || height == 0 || !is_plausible_dimensions(width, height) {
        return None;
    }

    let mut fps = None;
    if r.bit()? == 1 {
        fps = parse_h264_vui_fps(&mut r, frame_mbs_only == 1);
    }

    Some(VideoInfo {
        codec: "h264",
        width,
        height,
        fps,
    })
}

/// VUI timing info → frame rate. `progressive` halves the field rate.
fn parse_h264_vui_fps(r: &mut BitReader<'_>, progressive: bool) -> Option<f64> {
    if r.bit()? == 1 {
        let aspect_ratio_idc = r.bits(8)?;
        if aspect_ratio_idc == 255 {
            r.skip(16)?;
            r.skip(16)?;
        }
    }
    if r.bit()? == 1 {
        r.skip(1)?; // overscan_appropriate_flag
    }
    if r.bit()? == 1 {
        r.skip(3)?; // video_format
        r.skip(1)?; // video_full_range_flag
        if r.bit()? == 1 {
            r.skip(8)?;
            r.skip(8)?;
            r.skip(8)?;
        }
    }
    if r.bit()? == 1 {
        r.ue()?; // chroma_sample_loc_type_top_field
        r.ue()?; // chroma_sample_loc_type_bottom_field
    }
    if r.bit()? != 1 {
        return None; // timing_info_present_flag
    }
    let num_units_in_tick = r.bits(32)?;
    let time_scale = r.bits(32)?;
    if num_units_in_tick == 0 {
        return None;
    }
    let mut fps = time_scale as f64 / num_units_in_tick as f64;
    if !progressive {
        fps /= 2.0;
    }
    Some(fps)
}

/// Parse an HEVC SPS NAL (payload **without** the Annex-B start code).
///
/// Width/height only: reaching the HEVC VUI means walking `st_ref_pic_set`,
/// which is not worth the risk for a quality tag. The probe derives HEVC frame
/// rate from PTS deltas instead.
pub fn parse_hevc_sps(nal: &[u8]) -> Option<VideoInfo> {
    if nal.len() < 12 {
        return None;
    }
    let nal_type = (nal[0] >> 1) & 0x3F;
    if nal_type != 33 {
        return None;
    }
    let rbsp = unescape(&nal[2..]);
    let mut r = BitReader::new(&rbsp);

    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.bits(3)?;
    r.skip(1)?; // sps_temporal_id_nesting_flag

    // profile_tier_level(1, max_sub_layers_minus1)
    r.skip(2 + 1 + 5)?; // profile_space, tier_flag, profile_idc
    r.skip(32)?; // general_profile_compatibility_flag[32]
    r.skip(4)?; // progressive/interlaced/non_packed/frame_only
    r.skip(43)?; // reserved_zero_43bits
    r.skip(1)?; // general_inbld_flag / reserved
    r.skip(8)?; // general_level_idc
    let mut sub_profile = [0u32; 8];
    let mut sub_level = [0u32; 8];
    for i in 0..max_sub_layers_minus1 as usize {
        sub_profile[i] = r.bit()?;
        sub_level[i] = r.bit()?;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if sub_profile[i] == 1 {
            r.skip(2 + 1 + 5 + 32 + 4 + 43 + 1)?;
        }
        if sub_level[i] == 1 {
            r.skip(8)?;
        }
    }

    r.ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = r.ue()?;
    if chroma_format_idc == 3 {
        r.skip(1)?; // separate_colour_plane_flag
    }
    let mut width = r.ue()?;
    let mut height = r.ue()?;
    if r.bit()? == 1 {
        let left = r.ue()?;
        let right = r.ue()?;
        let top = r.ue()?;
        let bottom = r.ue()?;
        // The conformance window is expressed in chroma sample units.
        let sub_w = if matches!(chroma_format_idc, 1 | 2) {
            2
        } else {
            1
        };
        let sub_h = if chroma_format_idc == 1 { 2 } else { 1 };
        width = width.saturating_sub((left + right) * sub_w);
        height = height.saturating_sub((top + bottom) * sub_h);
    }
    if width == 0 || height == 0 || !is_plausible_dimensions(width, height) {
        return None;
    }

    Some(VideoInfo {
        codec: "hevc",
        width,
        height,
        fps: None,
    })
}

/// Parse whichever SPS kind the NAL carries.
pub fn parse_sps(nal: &[u8]) -> Option<VideoInfo> {
    if nal.is_empty() {
        return None;
    }
    if nal[0] & 0x1F == 7 {
        return parse_h264_sps(nal);
    }
    if nal.len() >= 2 && (nal[0] >> 1) & 0x3F == 33 {
        return parse_hevc_sps(nal);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real H.264 SPS captured from the Hunan Changde IPTV multicast
    /// `239.76.253.151:9000` (CCTV-1), ffprobe-verified as 1920x1080.
    const H264_SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x29, 0xac, 0x2b, 0x40, 0x3c, 0x02, 0x23, 0xef, 0x01, 0x10, 0x00, 0x00,
        0x3e, 0x80, 0x00, 0x0c, 0x35, 0x0e, 0x00, 0x00, 0x30, 0x1e, 0xe6, 0x20, 0x00, 0x02, 0xb4,
        0x62, 0x6e, 0xf2, 0xe0, 0xf8, 0xe1, 0x35, 0x00, 0x00,
    ];

    /// Real HEVC SPS captured from `239.76.253.100:9000` (湖南卫视 UHD),
    /// ffprobe-verified as 3840x2160.
    const HEVC_SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x40, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
        0x00, 0x03, 0x00, 0x96, 0xa0, 0x01, 0xe0, 0x20, 0x02, 0x20, 0x7c, 0x4e, 0x5a, 0xd2, 0x90,
        0x84, 0x64, 0xb0, 0xc0, 0x6d, 0x42, 0x44, 0x82, 0x41, 0x00, 0x00, 0x03, 0x03, 0xe8, 0x00,
        0x00, 0x61, 0xa8, 0x08, 0x00,
    ];

    #[test]
    fn parses_a_real_h264_sps() {
        let info = parse_h264_sps(H264_SPS).expect("h264 sps");
        assert_eq!(info.codec, "h264");
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(info.quality(), QualityClass::Hd);
    }

    #[test]
    fn parses_a_real_hevc_sps() {
        let info = parse_hevc_sps(HEVC_SPS).expect("hevc sps");
        assert_eq!(info.codec, "hevc");
        assert_eq!((info.width, info.height), (3840, 2160));
        assert_eq!(info.quality(), QualityClass::Uhd);
        assert!(info.fps.is_none(), "hevc fps comes from pts deltas");
    }

    #[test]
    fn rejects_a_non_sps_nal() {
        // NAL type 5 (IDR slice) must not parse.
        let nal = [0x65u8, 0x88, 0x84, 0x00, 0x11];
        assert!(parse_h264_sps(&nal).is_none());
        assert!(parse_sps(&nal).is_none());
    }

    #[test]
    fn rejects_a_truncated_sps() {
        assert!(parse_h264_sps(&H264_SPS[..6]).is_none());
        assert!(parse_hevc_sps(&HEVC_SPS[..8]).is_none());
        assert!(parse_sps(&[]).is_none());
    }

    #[test]
    fn unescapes_emulation_prevention_bytes() {
        assert_eq!(unescape(&[0x00, 0x00, 0x03, 0x01]), vec![0x00, 0x00, 0x01]);
        assert_eq!(unescape(&[0x00, 0x00, 0x01]), vec![0x00, 0x00, 0x01]);
    }

    #[test]
    fn classifies_resolution() {
        assert_eq!(QualityClass::from_size(3840, 2160), QualityClass::Uhd);
        assert_eq!(QualityClass::from_size(1920, 1080), QualityClass::Hd);
        assert_eq!(QualityClass::from_size(1280, 720), QualityClass::Hd);
        assert_eq!(QualityClass::from_size(720, 576), QualityClass::Sd);
    }

    #[test]
    fn plausibility_gate_rejects_dirty_dimensions() {
        for (w, h) in [(12, 8), (1, 5), (32, 416), (112, 16), (16, 16)] {
            assert!(!is_plausible_dimensions(w, h), "{w}x{h} must be rejected");
        }
        for (w, h) in [
            (160, 120),
            (720, 576),
            (1280, 720),
            (1920, 1080),
            (3840, 2160),
        ] {
            assert!(is_plausible_dimensions(w, h), "{w}x{h} is plausible");
        }
    }

    /// Build a minimal H.264 SPS bitstream for a given macroblock size, proving
    /// the parser itself rejects an implausible resolution (`32x416`) instead of
    /// handing it to the tag writer.
    fn synthetic_h264_sps(width_mbs: u32, height_map_units: u32) -> Vec<u8> {
        fn ue(v: u32) -> String {
            let code = format!("{:b}", v + 1);
            format!("{}{}", "0".repeat(code.len() - 1), code)
        }
        let mut bits = String::new();
        bits.push_str(&format!("{:08b}", 66)); // profile_idc
        bits.push_str(&format!("{:08b}", 0)); // constraint flags
        bits.push_str(&format!("{:08b}", 30)); // level_idc
        bits.push_str(&ue(0)); // seq_parameter_set_id
        bits.push_str(&ue(0)); // log2_max_frame_num_minus4
        bits.push_str(&ue(0)); // pic_order_cnt_type
        bits.push_str(&ue(0)); // log2_max_pic_order_cnt_lsb_minus4
        bits.push_str(&ue(1)); // max_num_ref_frames
        bits.push('0'); // gaps_in_frame_num_value_allowed_flag
        bits.push_str(&ue(width_mbs - 1));
        bits.push_str(&ue(height_map_units - 1));
        bits.push('1'); // frame_mbs_only_flag
        bits.push('1'); // direct_8x8_inference_flag
        bits.push('0'); // frame_cropping_flag
        bits.push('0'); // vui_parameters_present_flag
        bits.push('1'); // rbsp_trailing_bits
        while bits.len() % 8 != 0 {
            bits.push('0');
        }
        let mut nal = vec![0x67u8];
        for chunk in bits.as_bytes().chunks(8) {
            let s = std::str::from_utf8(chunk).unwrap();
            nal.push(u8::from_str_radix(s, 2).unwrap());
        }
        nal
    }

    #[test]
    fn parser_rejects_an_implausible_sps() {
        // 2x26 macroblocks = 32x416 (one of the persisted dirty samples).
        let dirty = synthetic_h264_sps(2, 26);
        assert!(parse_h264_sps(&dirty).is_none());
        // Same builder at a valid 1920x1088 (20x68 macroblocks) parses.
        let good = synthetic_h264_sps(120, 68);
        let info = parse_h264_sps(&good).expect("valid synthetic SPS");
        assert_eq!((info.width, info.height), (1920, 1088));
        assert!(info.is_plausible());
    }
}
