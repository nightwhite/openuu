use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::protocol::{DevicePlatform, Orientation, ViewportSpec};

pub const MIN_LONG_SIDE: u32 = 800;
pub const MIN_SHORT_SIDE: u32 = 525;
pub const MIN_PHONE_PORTRAIT_WIDTH: u32 = 540;
pub const LADDER_STEP: u32 = 10;
pub const PORTRAIT_MAX_PIXELS: (u32, u32) = (2160, 4320);
pub const LANDSCAPE_MAX_PIXELS: (u32, u32) = (6144, 3840);
pub const TABLET_SCALE_FACTOR: f64 = 1.24;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum VirtualDisplayError {
    #[error("viewport dimensions must be positive and non-zero")]
    InvalidViewport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalMode {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayModePlan {
    pub base_width: u32,
    pub ratio: f64,
    pub modes_ascending: Vec<LogicalMode>,
    pub registration_order: Vec<LogicalMode>,
}

pub fn filter_ladder_widths(from: u32, through: u32) -> Vec<u32> {
    if from > through {
        return Vec::new();
    }
    let widths: Vec<u32> = (from..=through).step_by(LADDER_STEP as usize).collect();
    let set: HashSet<u32> = widths.iter().copied().collect();
    widths
        .into_iter()
        .filter(|&w| w % 2 == 0 || !set.contains(&((w + 1) / 2)))
        .collect()
}

pub fn compute_mode_plan(
    viewport: &ViewportSpec,
    platform: DevicePlatform,
    chosen_base_width: Option<u32>,
) -> Result<DisplayModePlan, VirtualDisplayError> {
    if viewport.width == 0
        || viewport.height == 0
        || !viewport.scale.is_finite()
        || viewport.scale <= 0.0
    {
        return Err(VirtualDisplayError::InvalidViewport);
    }

    let short = viewport.width.min(viewport.height) as f64;
    let long = viewport.width.max(viewport.height) as f64;
    let raw_ratio = match viewport.orientation {
        Orientation::Portrait => (long / short).clamp(1.0, 2.5),
        Orientation::Landscape => (short / long).clamp(0.3, 1.0),
    };

    let (base_width, ladder_widths) = match (platform, viewport.orientation) {
        (DevicePlatform::Ios | DevicePlatform::Android, Orientation::Portrait) => {
            let max_width = (PORTRAIT_MAX_PIXELS.0 / 2)
                .min(((PORTRAIT_MAX_PIXELS.1 as f64 / 2.0) / raw_ratio).floor() as u32);
            let all: Vec<u32> = (MIN_PHONE_PORTRAIT_WIDTH..=max_width)
                .step_by(LADDER_STEP as usize)
                .collect();
            let standard = all
                .into_iter()
                .find(|&w| ((w as f64) * raw_ratio).round() >= MIN_LONG_SIDE as f64)
                .unwrap_or(max_width);
            let base = chosen_base_width
                .unwrap_or(standard)
                .clamp(standard, max_width);
            (base, filter_ladder_widths(base, max_width))
        }
        _ => {
            let pixels = match viewport.orientation {
                Orientation::Portrait => PORTRAIT_MAX_PIXELS,
                Orientation::Landscape => LANDSCAPE_MAX_PIXELS,
            };
            let limit = (pixels.0 / 2)
                .min(((pixels.1 as f64 / 2.0) / raw_ratio).floor() as u32);
            let (min_w, min_h) = match viewport.orientation {
                Orientation::Portrait => (MIN_SHORT_SIDE, MIN_LONG_SIDE),
                Orientation::Landscape => (MIN_LONG_SIDE, MIN_SHORT_SIDE),
            };
            let threshold =
                min_w.max((((min_h as f64) - 0.5) / raw_ratio).ceil() as u32);

            let wanted = match (platform, viewport.orientation) {
                (DevicePlatform::IpadOs, Orientation::Portrait) => {
                    Some(((short / viewport.scale) / TABLET_SCALE_FACTOR).round() as u32)
                }
                (DevicePlatform::IpadOs, Orientation::Landscape) => {
                    Some(((long / viewport.scale) / TABLET_SCALE_FACTOR).round() as u32)
                }
                (DevicePlatform::MacOs, Orientation::Portrait) => {
                    Some((short / viewport.scale).round() as u32)
                }
                (DevicePlatform::MacOs, Orientation::Landscape) => {
                    Some((long / viewport.scale).round() as u32)
                }
                _ => None,
            };

            let standard = wanted.unwrap_or(threshold).clamp(threshold, limit);
            let top = filter_ladder_widths(standard, limit.min(standard * 2))
                .last()
                .copied()
                .unwrap_or(standard);
            let base = chosen_base_width.unwrap_or(standard).clamp(standard, top);
            (base, filter_ladder_widths(base, limit.min(base * 2)))
        }
    };

    let modes_ascending: Vec<LogicalMode> = ladder_widths
        .into_iter()
        .map(|width| LogicalMode {
            width,
            height: ((width as f64) * raw_ratio).round() as u32,
        })
        .collect();
    let registration_order: Vec<LogicalMode> = modes_ascending.iter().copied().rev().collect();

    Ok(DisplayModePlan {
        base_width,
        ratio: raw_ratio,
        modes_ascending,
        registration_order,
    })
}

pub fn width_to_fit_window(
    plan: &DisplayModePlan,
    window_w: f64,
    window_h: f64,
    usable_w: f64,
    usable_h: f64,
    current_width: u32,
) -> u32 {
    let tolerance = 2.0;
    if (window_w <= usable_w + tolerance && window_h <= usable_h + tolerance)
        || usable_w <= 0.0
        || usable_h <= 0.0
    {
        return current_width;
    }
    let base = current_width as f64;
    let needed = (base * window_w / usable_w)
        .max(base * window_h / usable_h)
        .ceil() as u32;
    plan.modes_ascending
        .iter()
        .find(|m| m.width >= needed)
        .or_else(|| plan.modes_ascending.last())
        .map(|m| m.width)
        .unwrap_or(current_width)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_portrait_starts_at_540_and_meets_hidpi_floor() {
        let vp = ViewportSpec {
            width: 1320,
            height: 2868,
            scale: 3.0,
            orientation: Orientation::Portrait,
            virtual_display: true,
        };
        let plan = compute_mode_plan(&vp, DevicePlatform::Ios, None).unwrap();
        assert_eq!(plan.base_width, 540);
        // Preserve 1320x2868 phone aspect ratio (~2.1727) rather than clamping at 2.0.
        assert!((plan.ratio - (2868.0 / 1320.0)).abs() < 0.001);
        assert_eq!(plan.modes_ascending[0].height, 1173);
        assert!(plan.modes_ascending.iter().all(|m| {
            m.width.max(m.height) >= MIN_LONG_SIDE
                && m.width.min(m.height) >= MIN_SHORT_SIDE
                && m.width * 2 <= PORTRAIT_MAX_PIXELS.0
                && m.height * 2 <= PORTRAIT_MAX_PIXELS.1
        }));
        assert!(plan.registration_order.first().unwrap().width >= plan.base_width);
        assert_eq!(
            plan.registration_order.len(),
            plan.modes_ascending.len()
        );
        assert_eq!(
            plan.registration_order.first(),
            plan.modes_ascending.last()
        );
    }

    #[test]
    fn tablet_landscape_scales_for_readability() {
        let vp = ViewportSpec {
            width: 2732,
            height: 2048,
            scale: 2.0,
            orientation: Orientation::Landscape,
            virtual_display: true,
        };
        let plan = compute_mode_plan(&vp, DevicePlatform::IpadOs, None).unwrap();
        assert!(plan.base_width >= MIN_LONG_SIDE);
        assert!(plan.modes_ascending.iter().all(|m| {
            m.width * 2 <= LANDSCAPE_MAX_PIXELS.0 && m.height * 2 <= LANDSCAPE_MAX_PIXELS.1
        }));
        let fit = width_to_fit_window(&plan, 1250.0, 900.0, 1100.0, 820.0, plan.base_width);
        assert!(fit > plan.base_width);
    }

    #[test]
    fn excludes_double_minus_one_widths_and_enforces_hidpi_floor() {
        // Explicit check that `w` odd where `(w + 1) / 2` is present (e.g., 871 + 1741) is excluded.
        let filtered = filter_ladder_widths(871, 1751);
        assert!(filtered.contains(&871));
        assert!(!filtered.contains(&1741));
        assert!(filtered.contains(&1751));

        let bad_vp = ViewportSpec {
            width: 0,
            height: 1000,
            scale: 2.0,
            orientation: Orientation::Portrait,
            virtual_display: true,
        };
        assert_eq!(
            compute_mode_plan(&bad_vp, DevicePlatform::Android, None),
            Err(VirtualDisplayError::InvalidViewport)
        );
    }
}
