//! H.264 encoding with OpenH264 (built from source; no system library).

use crate::source::{Frame, scale_bgra};
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode, UsageType,
};
use openh264::formats::{BgraSliceU8, YUVBuffer};

pub(crate) struct H264Encoder {
    enc: Encoder,
    yuv: YUVBuffer,
    width: usize,
    height: usize,
}

impl H264Encoder {
    pub fn new(width: usize, height: usize, fps: u32, bitrate_bps: u32) -> Result<Self, String> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(true)
            .adaptive_quantization(false)
            .background_detection(false)
            // We decide when keyframes happen (Discord's interval and PLI).
            .intra_frame_period(IntraFramePeriod::from_num_frames(0));
        let enc = Encoder::with_api_config(OpenH264API::from_source(), config).map_err(|e| e.to_string())?;
        Ok(Self { enc, yuv: YUVBuffer::new(width, height), width, height })
    }

    /// Encodes one frame into Annex-B H.264. Returns the bitstream and
    /// whether it is a keyframe, or `None` if the encoder produced nothing.
    pub fn encode(&mut self, frame: &Frame, keyframe: bool) -> Option<(Vec<u8>, bool)> {
        let scaled;
        let bgra = if frame.width == self.width && frame.height == self.height {
            &frame.bgra
        } else {
            scaled = scale_bgra(&frame.bgra, frame.width, frame.height, self.width, self.height);
            &scaled
        };
        self.yuv.read_bgra8(BgraSliceU8::new(bgra, (self.width, self.height)));
        if keyframe {
            self.enc.force_intra_frame();
        }
        let bitstream = self.enc.encode(&self.yuv).ok()?;
        let kind = bitstream.frame_type();
        if matches!(kind, FrameType::Skip | FrameType::Invalid) {
            return None;
        }
        let data = bitstream.to_vec();
        if data.is_empty() {
            return None;
        }
        Some((data, matches!(kind, FrameType::IDR | FrameType::I)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtp::split_annexb;
    use crate::source::{FrameSource, TestPattern};

    #[test]
    fn encodes_test_pattern_with_keyframes_on_demand() {
        let mut enc = H264Encoder::new(320, 180, 30, 500_000).unwrap();
        let mut src = TestPattern::new(320, 180);
        let (first, key) = enc.encode(&src.frame().unwrap(), true).unwrap();
        assert!(key);
        let types: Vec<u8> = split_annexb(&first).iter().map(|n| n[0] & 0x1F).collect();
        assert!(types.contains(&7) && types.contains(&8) && types.contains(&5), "SPS, PPS and IDR: {types:?}");
        let (_, key) = enc.encode(&src.frame().unwrap(), false).unwrap();
        assert!(!key);
        let (_, key) = enc.encode(&src.frame().unwrap(), true).unwrap();
        assert!(key);
    }
}
