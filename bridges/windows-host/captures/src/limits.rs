//! Platform-independent limits and bitstream checks for the negotiated
//! H.264 profile.
//!
//! The host daemon negotiates `profile-level-id=42e01f` (Constrained
//! Baseline, level 3.1) with the remote peer, so the encoder must not emit
//! anything outside that contract. Level 3.1 (ITU-T H.264 Annex A, table A-1)
//! allows at most 3600 macroblocks per frame and 108000 macroblocks per
//! second; one macroblock covers 16x16 pixels.
//!
//! Everything in this module is plain arithmetic over bytes, so the rules can
//! be tested without a Windows machine.

/// Macroblock count of a frame: `ceil(width/16) * ceil(height/16)`.
pub fn macroblocks(width: u32, height: u32) -> u32 {
    let width_mb = width.div_ceil(16);
    let height_mb = height.div_ceil(16);
    width_mb.saturating_mul(height_mb)
}

/// Level limits of the negotiated profile.
#[derive(Clone, Copy, Debug)]
pub struct LevelLimits {
    /// Maximum macroblocks per frame (level 3.1: 3600).
    pub max_macroblocks: u32,
    /// Maximum macroblocks per second (level 3.1: 108000).
    pub max_macroblocks_per_second: u32,
    /// Frame rate the limits are evaluated against (the negotiated 30 fps).
    pub frame_rate: u32,
}

impl LevelLimits {
    /// Level 3.1 as negotiated by `profile-level-id=42e01f`, evaluated at the
    /// negotiated 30 fps.
    pub const fn level_3_1() -> Self {
        Self {
            max_macroblocks: 3600,
            max_macroblocks_per_second: 108_000,
            frame_rate: 30,
        }
    }

    /// Level 3.1 evaluated at the session's frame-rate cap. The macroblock
    /// rate is what level 3.1 actually constrains, so a 60 fps session only
    /// gets half the frame area budget. An unlimited frame-rate cap is
    /// treated as 60 fps, the practical display bound.
    pub const fn level_3_1_at(frame_rate: u32) -> Self {
        Self {
            max_macroblocks: 3600,
            max_macroblocks_per_second: 108_000,
            frame_rate,
        }
    }

    /// Whether a frame of `width` x `height` fits the limits at the
    /// configured frame rate.
    ///
    /// Besides the macroblock area and rate, Annex A caps each side of the
    /// frame: one side in macroblocks squared must not exceed 8 x MaxFS
    /// (level 3.1: at most 169 macroblocks = 2704 pixels per side). That
    /// rejects extreme aspect ratios the area alone would allow (a 9472x96
    /// frame has 588-macroblock sides, far beyond the limit).
    pub fn fits(&self, width: u32, height: u32) -> bool {
        let width_mb = width.div_ceil(16) as u64;
        let height_mb = height.div_ceil(16) as u64;
        let max_macroblocks = self.max_macroblocks as u64;
        let side_limit = 8 * max_macroblocks;
        let blocks = width_mb.saturating_mul(height_mb);
        blocks <= max_macroblocks
            && blocks.saturating_mul(self.frame_rate as u64)
                <= self.max_macroblocks_per_second as u64
            && width_mb * width_mb <= side_limit
            && height_mb * height_mb <= side_limit
    }

    /// Largest even-sized frame with the original aspect ratio that fits the
    /// limits.
    ///
    /// The window is never enlarged: a window that already fits is returned
    /// unchanged (only rounded down to even dimensions, which NV12 needs).
    /// The result keeps the aspect ratio, so the video processor scales the
    /// picture instead of cropping it.
    pub fn limit_size(&self, width: u32, height: u32) -> (u32, u32) {
        let width = (width.max(1) & !1).max(2);
        let height = (height.max(1) & !1).max(2);
        if self.fits(width, height) {
            return (width, height);
        }
        // Binary search over a 1/1024 scale: the coarsest step is far below
        // one macroblock, so the result is within a fraction of a percent of
        // the largest fitting size.
        let mut best = 0u32;
        let (mut low, mut high) = (0u32, 1024u32);
        while low <= high {
            let mid = (low + high) / 2;
            if mid == 0 {
                low = 1;
                continue;
            }
            let scaled = scale_even(width, height, mid);
            if self.fits(scaled.0, scaled.1) {
                best = mid;
                low = mid + 1;
            } else {
                high = mid - 1;
            }
        }
        if best == 0 {
            return (2, 2);
        }
        scale_even(width, height, best)
    }
}

/// Scales by `numerator/1024` and rounds down to even dimensions. The
/// multiply is done in `u64` so extreme (even attacker-supplied) dimensions
/// cannot overflow.
fn scale_even(width: u32, height: u32, numerator: u32) -> (u32, u32) {
    let scaled_width =
        (((width as u64 * numerator as u64) / 1024).min(u32::MAX as u64) as u32).max(2) & !1;
    let scaled_height =
        (((height as u64 * numerator as u64) / 1024).min(u32::MAX as u64) as u32).max(2) & !1;
    (scaled_width, scaled_height)
}

/// Maximum VCL bitrate of level 3.1 (ITU-T H.264 Annex A, table A-1:
/// 14000 kbit/s).
pub const LEVEL_3_1_MAX_BITRATE_BPS: u32 = 14_000_000;

/// Clamps a requested bitrate to the level 3.1 maximum.
pub fn clamp_bitrate(bitrate_bps: u32) -> u32 {
    bitrate_bps.min(LEVEL_3_1_MAX_BITRATE_BPS)
}

/// Splits an Annex-B byte stream into its NAL units (without the start
/// codes). Both three-byte (`00 00 01`) and four-byte (`00 00 00 01`) start
/// codes are recognised.
pub fn parse_annex_b(bytes: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut start: Option<usize> = None;
    let mut index = 0usize;
    while index + 3 <= bytes.len() {
        if bytes[index] == 0 && bytes[index + 1] == 0 && bytes[index + 2] == 1 {
            if let Some(begin) = start {
                let unit = &bytes[begin..index];
                if !unit.is_empty() {
                    units.push(unit);
                }
            }
            start = Some(index + 3);
            index += 3;
            continue;
        }
        index += 1;
    }
    if let Some(begin) = start {
        let unit = &bytes[begin..];
        if !unit.is_empty() {
            units.push(unit);
        }
    }
    units
}

/// NAL unit type of a NAL unit (the low five bits of its header byte).
pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().copied().unwrap_or(0) & 0x1F
}

/// The fields of an H.264 sequence parameter set that the negotiation
/// depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpsInfo {
    /// `profile_idc` (66 = Baseline).
    pub profile_idc: u8,
    /// The constraint flags byte (`constraint_set0..5` plus reserved bits).
    pub constraint_flags: u8,
    /// `level_idc` (31 = level 3.1).
    pub level_idc: u8,
}

impl SpsInfo {
    /// Whether the stream is constrained baseline, as `42e01f` requires.
    pub fn is_constrained_baseline(&self) -> bool {
        self.profile_idc == 66 && self.constraint_flags & 0x40 != 0
    }
}

/// Reads `profile_idc`, the constraint flags and `level_idc` from a sequence
/// parameter set NAL unit.
pub fn sps_info(nal: &[u8]) -> Option<SpsInfo> {
    if nal.len() < 4 || nal_type(nal) != 7 {
        return None;
    }
    Some(SpsInfo {
        profile_idc: nal[1],
        constraint_flags: nal[2],
        level_idc: nal[3],
    })
}

/// `profile_idc` of the negotiated `profile-level-id=42e01f`.
pub const NEGOTIATED_PROFILE_IDC: u8 = 66;
/// `level_idc` of the negotiated `profile-level-id=42e01f` (level 3.1).
pub const NEGOTIATED_LEVEL_IDC: u8 = 31;

/// Byte cap for the parameter-set start buffer. At the default 4 Mbps a
/// frame stays well under 100 KiB; 1 MiB covers a start spread over several
/// frames and fails fast when an encoder never completes its parameter sets.
pub const START_BUFFER_MAX_BYTES: usize = 1024 * 1024;

/// What the encoder should do with a sample it just received.
#[derive(Debug)]
pub enum PushResult {
    /// The negotiated parameter sets are not complete yet; nothing is
    /// emitted.
    Buffering,
    /// The start completed: emit these buffered access units in order, each
    /// with its own timestamp.
    Start(Vec<(i64, Vec<u8>)>),
    /// The stream start is complete; emit the sample as-is.
    PassThrough,
}

/// The access units to emit for one pushed sample.
///
/// `Start` already carries the buffered units *including* the sample just
/// pushed, `PassThrough` means the sample itself is emitted once. Collecting
/// the decision here keeps the encoder from emitting a sample twice (which
/// would duplicate NAL units on the wire) and makes the rule testable without
/// Windows.
pub fn frames_to_emit(result: PushResult, pts_us: i64, sample: &[u8]) -> Vec<(i64, Vec<u8>)> {
    match result {
        PushResult::Buffering => Vec::new(),
        PushResult::Start(units) => units,
        PushResult::PassThrough => vec![(pts_us, sample.to_vec())],
    }
}

/// Buffers the access units of a fresh encoder generation until a compatible
/// sequence parameter set, a picture parameter set and an IDR have all been
/// seen.
///
/// Hardware encoders may emit SPS, PPS and IDR in separate access units, so
/// the first frame cannot be required to carry all of them at once. Once the
/// start is complete, later parameter sets are still checked: an
/// incompatible sequence parameter set appearing mid-generation is an error,
/// not something to forward.
#[derive(Debug)]
pub struct StartBuffer {
    buffered: Vec<(i64, Vec<u8>)>,
    buffered_bytes: usize,
    max_bytes: usize,
    started: bool,
    saw_compatible_sps: bool,
    saw_pps: bool,
    saw_idr: bool,
}

impl StartBuffer {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            buffered: Vec::new(),
            buffered_bytes: 0,
            max_bytes,
            started: false,
            saw_compatible_sps: false,
            saw_pps: false,
            saw_idr: false,
        }
    }

    /// Feeds one access unit. While the start is incomplete the unit is
    /// buffered (bounded by the cap, failing closed when it overflows); the
    /// returned [`PushResult`] tells the caller what to emit.
    pub fn push(&mut self, pts_us: i64, sample: &[u8]) -> Result<PushResult, String> {
        // Every sequence parameter set is checked against the contract,
        // before and after the start.
        for unit in parse_annex_b(sample) {
            match nal_type(unit) {
                7 => {
                    let Some(info) = sps_info(unit) else {
                        return Err("malformed sequence parameter set".into());
                    };
                    if !info.is_constrained_baseline() {
                        return Err(format!(
                            "encoder emitted profile_idc {} with constraint flags 0x{:02x}, but the peer contract requires constrained baseline (42e01f)",
                            info.profile_idc, info.constraint_flags
                        ));
                    }
                    if info.level_idc > NEGOTIATED_LEVEL_IDC {
                        return Err(format!(
                            "encoder emitted level_idc {}, but the peer contract allows at most {NEGOTIATED_LEVEL_IDC} (level 3.1)",
                            info.level_idc
                        ));
                    }
                    self.saw_compatible_sps = true;
                }
                8 => self.saw_pps = true,
                5 => self.saw_idr = true,
                _ => {}
            }
        }
        if self.started {
            return Ok(PushResult::PassThrough);
        }
        self.buffered.push((pts_us, sample.to_vec()));
        self.buffered_bytes += sample.len();
        if self.buffered_bytes > self.max_bytes {
            return Err(format!(
                "parameter-set start exceeded the {} buffered byte cap",
                self.max_bytes
            ));
        }
        if self.saw_compatible_sps && self.saw_pps && self.saw_idr {
            self.started = true;
            return Ok(PushResult::Start(std::mem::take(&mut self.buffered)));
        }
        Ok(PushResult::Buffering)
    }

    /// Whether the start has completed and samples pass through directly.
    pub fn started(&self) -> bool {
        self.started
    }
}

/// Verifies that an access unit is a valid start of the negotiated stream:
/// an IDR (keyframe) plus a sequence parameter set that matches constrained
/// baseline at level 3.1 or below.
///
/// This inspects the bytes that are actually sent to the peer, so it is the
/// authoritative check for the negotiated profile — the encoder configuration
/// alone cannot prove it.
pub fn verify_negotiated_access_unit(bytes: &[u8]) -> Result<(), String> {
    let units = parse_annex_b(bytes);
    let mut saw_idr = false;
    let mut sps: Option<SpsInfo> = None;
    for unit in &units {
        match nal_type(unit) {
            7 => {
                if sps.is_none() {
                    sps = sps_info(unit);
                }
            }
            5 => saw_idr = true,
            _ => {}
        }
    }
    if !saw_idr {
        return Err("first encoded access unit is not a keyframe (no IDR NAL unit)".into());
    }
    let Some(info) = sps else {
        return Err("first encoded access unit carries no sequence parameter set".into());
    };
    if !info.is_constrained_baseline() {
        return Err(format!(
            "encoder emitted profile_idc {} with constraint flags 0x{:02x}, but the peer contract requires constrained baseline (42e01f)",
            info.profile_idc, info.constraint_flags
        ));
    }
    if info.level_idc > NEGOTIATED_LEVEL_IDC {
        return Err(format!(
            "encoder emitted level_idc {}, but the peer contract allows at most {NEGOTIATED_LEVEL_IDC} (level 3.1)",
            info.level_idc
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: LevelLimits = LevelLimits::level_3_1();

    #[test]
    fn macroblock_count_rounds_up_to_whole_macroblocks() {
        assert_eq!(macroblocks(1280, 720), 3600);
        assert_eq!(macroblocks(1920, 1080), 8160);
        assert_eq!(macroblocks(1, 1), 1);
        assert_eq!(macroblocks(16, 16), 1);
        assert_eq!(macroblocks(17, 17), 4);
    }

    #[test]
    fn level_3_1_limits_are_the_documented_ones() {
        assert_eq!(LIMITS.max_macroblocks, 3600);
        assert_eq!(LIMITS.max_macroblocks_per_second, 108_000);
        assert_eq!(LIMITS.frame_rate, 30);
    }

    #[test]
    fn hd_720p_is_kept_because_it_fits_exactly() {
        assert!(LIMITS.fits(1280, 720));
        assert_eq!(LIMITS.limit_size(1280, 720), (1280, 720));
    }

    #[test]
    fn hd_1080p_is_scaled_down_to_the_level_3_1_area() {
        let (width, height) = LIMITS.limit_size(1920, 1080);
        assert!(LIMITS.fits(width, height));
        assert!(width < 1920 && height < 1080);
        // The aspect ratio is preserved (16:9 within rounding).
        let width_ratio = width as f64 / 1920.0;
        let height_ratio = height as f64 / 1080.0;
        assert!((width_ratio - height_ratio).abs() < 0.01);
        assert_eq!(width % 2, 0);
        assert_eq!(height % 2, 0);
    }

    #[test]
    fn square_windows_are_limited_by_area_not_by_the_longest_edge() {
        // 1280x1280 is 6400 macroblocks: the "longest edge <= 1280" rule
        // would let it through, the area rule does not.
        assert!(!LIMITS.fits(1280, 1280));
        let (width, height) = LIMITS.limit_size(1280, 1280);
        assert!(LIMITS.fits(width, height));
        assert_eq!(width, height);
    }

    #[test]
    fn portrait_windows_are_kept() {
        assert!(LIMITS.fits(720, 1280));
        assert_eq!(LIMITS.limit_size(720, 1280), (720, 1280));
    }

    #[test]
    fn odd_dimensions_are_rounded_down_and_never_enlarged() {
        // 1919x1079 must not become 1920x1080 (that would be an upscale).
        let (width, height) = LIMITS.limit_size(1919, 1079);
        assert!(width <= 1918 && height <= 1078);
        assert!(LIMITS.fits(width, height));
        let (width, height) = LIMITS.limit_size(1279, 719);
        assert!(width <= 1278 && height <= 718);
    }

    #[test]
    fn extreme_aspect_ratios_are_capped_per_side() {
        // A 10000x100 frame fits the 3600-macroblock area (625*7 = 4375 is
        // over, and scaled variants fit) but Annex A also caps each side at
        // sqrt(8 * MaxFS) = 169 macroblocks = 2704 pixels, so the width can
        // never exceed that.
        let (width, height) = LIMITS.limit_size(10_000, 100);
        assert!(LIMITS.fits(width, height));
        assert!(width <= 2704);
        assert!(width >= height * 50);
        let (width, height) = LIMITS.limit_size(100, 10_000);
        assert!(LIMITS.fits(width, height));
        assert!(height <= 2704);
        assert!(height >= width * 50);
    }

    #[test]
    fn huge_dimensions_do_not_overflow_or_panic() {
        assert_eq!(LIMITS.limit_size(u32::MAX, u32::MAX), (2, 2));
        assert!(!LIMITS.fits(u32::MAX, u32::MAX));
        assert_eq!(macroblocks(u32::MAX, u32::MAX), u32::MAX);
    }

    #[test]
    fn sixty_fps_halves_the_area_budget() {
        let limits = LevelLimits::level_3_1_at(60);
        // 1280x720 fits at 30 fps but its macroblock rate (216000/s) exceeds
        // the 108000/s the level allows.
        assert!(!limits.fits(1280, 720));
        let (width, height) = limits.limit_size(1280, 720);
        assert!(limits.fits(width, height));
        assert!(width < 1280);
    }

    #[test]
    fn bitrate_is_capped_at_the_level_3_1_maximum() {
        assert_eq!(clamp_bitrate(4_000_000), 4_000_000);
        assert_eq!(clamp_bitrate(20_000_000), LEVEL_3_1_MAX_BITRATE_BPS);
    }

    #[test]
    fn small_windows_are_never_enlarged() {
        assert_eq!(LIMITS.limit_size(320, 240), (320, 240));
        assert_eq!(LIMITS.limit_size(64, 48), (64, 48));
    }

    #[test]
    fn annex_b_units_are_split_on_both_start_code_lengths() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0xE0, 0x1F, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80,
        ];
        let units = parse_annex_b(&stream);
        assert_eq!(units.len(), 2);
        assert_eq!(nal_type(units[0]), 7);
        assert_eq!(nal_type(units[1]), 8);
    }

    #[test]
    fn sps_fields_are_read_from_the_bitstream() {
        // profile_idc 66 (baseline), constraint_set1 set, level_idc 31.
        let sps = [0x67u8, 66, 0x40, 31, 0xE9];
        let info = sps_info(&sps).expect("sps parsed");
        assert_eq!(info.profile_idc, 66);
        assert!(info.is_constrained_baseline());
        assert_eq!(info.level_idc, 31);

        // High profile (100) is outside the negotiated contract.
        let high = [0x67u8, 100, 0x00, 40];
        assert!(
            !sps_info(&high)
                .expect("sps parsed")
                .is_constrained_baseline()
        );
    }

    /// Builds an Annex-B access unit from raw NAL units.
    fn annex_b(units: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for unit in units {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unit);
        }
        out
    }

    #[test]
    fn negotiated_access_unit_is_accepted() {
        let sps = [0x67u8, 66, 0x40, 31, 0xE9];
        let pps = [0x68u8, 0xCE, 0x38, 0x80];
        let idr = [0x65u8, 0x88, 0x84, 0x00];
        let bytes = annex_b(&[&sps, &pps, &idr]);
        verify_negotiated_access_unit(&bytes).expect("negotiated stream accepted");
    }

    #[test]
    fn access_unit_without_keyframe_is_rejected() {
        let sps = [0x67u8, 66, 0x40, 31, 0xE9];
        let slice = [0x41u8, 0x9A, 0x00]; // non-IDR slice
        let bytes = annex_b(&[&sps, &slice]);
        assert!(verify_negotiated_access_unit(&bytes).is_err());
    }

    #[test]
    fn access_unit_with_other_profile_or_level_is_rejected() {
        let high = [0x67u8, 100, 0x00, 40];
        let idr = [0x65u8, 0x88, 0x84, 0x00];
        assert!(verify_negotiated_access_unit(&annex_b(&[&high, &idr])).is_err());

        let sps_4_0 = [0x67u8, 66, 0x40, 40]; // level 4.0
        assert!(verify_negotiated_access_unit(&annex_b(&[&sps_4_0, &idr])).is_err());
    }

    #[test]
    fn access_unit_without_parameter_set_is_rejected() {
        let idr = [0x65u8, 0x88, 0x84, 0x00];
        assert!(verify_negotiated_access_unit(&annex_b(&[&idr])).is_err());
    }

    fn compatible_sps() -> Vec<u8> {
        vec![0x67, 66, 0x40, 31, 0xE9]
    }

    fn incompatible_sps() -> Vec<u8> {
        // High profile (100) at level 4.0.
        vec![0x67, 100, 0x00, 40]
    }

    fn pps() -> Vec<u8> {
        vec![0x68, 0xCE, 0x38, 0x80]
    }

    fn idr() -> Vec<u8> {
        vec![0x65, 0x88, 0x84, 0x00]
    }

    #[test]
    fn split_parameter_sets_buffer_until_complete() {
        // Hardware encoders may emit SPS, PPS and IDR in separate access
        // units; the start is only complete once all three have been seen.
        let mut buffer = StartBuffer::new(START_BUFFER_MAX_BYTES);
        assert!(matches!(
            buffer.push(0, &annex_b(&[&compatible_sps()])).unwrap(),
            PushResult::Buffering
        ));
        assert!(matches!(
            buffer.push(1, &annex_b(&[&pps()])).unwrap(),
            PushResult::Buffering
        ));
        match buffer.push(2, &annex_b(&[&idr()])).unwrap() {
            PushResult::Start(units) => {
                assert_eq!(units.len(), 3);
                assert_eq!(units[0].0, 0);
                assert_eq!(units[1].0, 1);
                assert_eq!(units[2].0, 2);
            }
            other => panic!("expected Start, got {other:?}"),
        }
        // After the start, samples pass through directly.
        assert!(matches!(
            buffer.push(3, &annex_b(&[&idr()])).unwrap(),
            PushResult::PassThrough
        ));
        assert!(buffer.started());
    }

    #[test]
    fn combined_parameter_sets_start_immediately() {
        let mut buffer = StartBuffer::new(START_BUFFER_MAX_BYTES);
        match buffer
            .push(7, &annex_b(&[&compatible_sps(), &pps(), &idr()]))
            .unwrap()
        {
            PushResult::Start(units) => assert_eq!(units.len(), 1),
            other => panic!("expected Start, got {other:?}"),
        }
    }

    #[test]
    fn incompatible_sps_fails_even_after_the_start() {
        let mut buffer = StartBuffer::new(START_BUFFER_MAX_BYTES);
        buffer
            .push(0, &annex_b(&[&compatible_sps(), &pps(), &idr()]))
            .unwrap();
        // A later High-profile SPS must not slip into the stream.
        assert!(buffer.push(1, &annex_b(&[&incompatible_sps()])).is_err());
    }

    #[test]
    fn buffer_cap_fails_closed_when_parameter_sets_never_complete() {
        let mut buffer = StartBuffer::new(64);
        let no_params = annex_b(&[&idr()]);
        // No SPS/PPS ever arrives: buffering continues until the cap breaks
        // the loop with an error instead of buffering without bound.
        loop {
            match buffer.push(0, &no_params) {
                Ok(PushResult::Buffering) => continue,
                Ok(other) => panic!("unexpected {other:?} without parameter sets"),
                Err(_) => break,
            }
        }
    }

    #[test]
    fn every_pushed_sample_is_emitted_exactly_once() {
        let mut buffer = StartBuffer::new(START_BUFFER_MAX_BYTES);
        let sps = annex_b(&[&compatible_sps()]);
        let pps = annex_b(&[&pps()]);
        let key = annex_b(&[&idr()]);

        // While the parameter sets are incomplete nothing is emitted.
        let buffered = frames_to_emit(buffer.push(0, &sps).unwrap(), 0, &sps);
        assert!(buffered.is_empty());
        let buffered = frames_to_emit(buffer.push(1, &pps).unwrap(), 1, &pps);
        assert!(buffered.is_empty());

        // The start completes: the buffered units are emitted once each, the
        // last one being the sample that completed the start.
        let started = frames_to_emit(buffer.push(2, &key).unwrap(), 2, &key);
        assert_eq!(started.len(), 3);
        assert_eq!(
            started.iter().map(|(pts, _)| *pts).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(started[2].1, key);

        // Every later sample is passed through exactly once.
        let pass = frames_to_emit(buffer.push(3, &key).unwrap(), 3, &key);
        assert_eq!(pass.len(), 1);
        assert_eq!(pass[0].0, 3);
        assert_eq!(pass[0].1, key);
    }
}
