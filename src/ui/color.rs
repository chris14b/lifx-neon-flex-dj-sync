//! Color conversion utilities mapping LIFX 16-bit [`Hsbk`] values to `egui::Color32`.

use eframe::egui::Color32;

use crate::types::{Hsbk, ZONE_COUNT, ZoneFrame};

/// Converts a LIFX 16-bit [`Hsbk`] value into an approximate sRGB [`Color32`] for UI preview.
///
/// Pure HSB is converted to RGB, and when saturation is below 1.0 the white component is
/// subtly tinted according to `kelvin` (`1500..=9000`) so warm vs. cool whites are visible.
#[must_use]
pub fn hsbk_to_color32(color: Hsbk) -> Color32 {
    if color.brightness == 0 {
        return Color32::BLACK;
    }

    let (hue_deg, sat, val, kelvin) = color.to_normalized();
    let (r_hue, g_hue, b_hue) = hsv_to_rgb(hue_deg, sat, val);
    let (kr, kg, kb) = kelvin_tint(kelvin);

    // Blend Kelvin tint only on the desaturated/white fraction `(1 - sat)` so saturated hues
    // remain accurate while neutral whites reflect color temperature.
    let white_weight = (1.0 - sat).clamp(0.0, 1.0);
    let r = r_hue * (1.0 - white_weight + white_weight * kr);
    let g = g_hue * (1.0 - white_weight + white_weight * kg);
    let b = b_hue * (1.0 - white_weight + white_weight * kb);

    Color32::from_rgb(unit_to_u8(r), unit_to_u8(g), unit_to_u8(b))
}

/// Converts all 60 zones of a [`ZoneFrame`] into preview [`Color32`] values.
#[must_use]
pub fn zone_frame_to_colors(frame: &ZoneFrame) -> [Color32; ZONE_COUNT] {
    let mut out = [Color32::BLACK; ZONE_COUNT];
    for (idx, zone) in frame.zones().iter().enumerate() {
        out[idx] = hsbk_to_color32(*zone);
    }
    out
}

fn hsv_to_rgb(hue_deg: f32, sat: f32, val: f32) -> (f32, f32, f32) {
    let h = hue_deg.rem_euclid(360.0) / 60.0;
    let s = sat.clamp(0.0, 1.0);
    let v = val.clamp(0.0, 1.0);

    let c = v * s;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let m = v - c;

    let (r1, g1, b1) = if h < 1.0 {
        (c, x, 0.0)
    } else if h < 2.0 {
        (x, c, 0.0)
    } else if h < 3.0 {
        (0.0, c, x)
    } else if h < 4.0 {
        (0.0, x, c)
    } else if h < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };

    (r1 + m, g1 + m, b1 + m)
}

/// Approximate Tanner Helland Kelvin-to-RGB tint normalized to `[0.0, 1.0]`.
fn kelvin_tint(kelvin: u16) -> (f32, f32, f32) {
    let temp = (f32::from(kelvin.clamp(1500, 9000))) / 100.0;

    let r = if temp <= 66.0 {
        255.0
    } else {
        329.698_73 * (temp - 60.0).powf(-0.133_204_76)
    };

    let g = if temp <= 66.0 {
        99.470_8 * temp.ln() - 161.119_57
    } else {
        288.122_16 * (temp - 60.0).powf(-0.075_514_85)
    };

    let b = if temp >= 66.0 {
        255.0
    } else if temp <= 19.0 {
        0.0
    } else {
        138.517_73 * (temp - 10.0).ln() - 305.044_8
    };

    (
        (r / 255.0).clamp(0.0, 1.0),
        (g / 255.0).clamp(0.0, 1.0),
        (b / 255.0).clamp(0.0, 1.0),
    )
}

#[inline]
fn unit_to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsbk_to_color32_maps_black_primaries_and_kelvin_whites() {
        assert_eq!(hsbk_to_color32(Hsbk::OFF), Color32::BLACK);

        let red = hsbk_to_color32(Hsbk::from_normalized(0.0, 1.0, 1.0, 3500));
        assert_eq!(red, Color32::from_rgb(255, 0, 0));

        let green = hsbk_to_color32(Hsbk::from_normalized(120.0, 1.0, 1.0, 3500));
        assert_eq!(green, Color32::from_rgb(0, 255, 0));

        let blue = hsbk_to_color32(Hsbk::from_normalized(240.0, 1.0, 1.0, 3500));
        assert_eq!(blue, Color32::from_rgb(0, 0, 255));

        let warm = hsbk_to_color32(Hsbk::from_normalized(0.0, 0.0, 1.0, 2500));
        let cool = hsbk_to_color32(Hsbk::from_normalized(0.0, 0.0, 1.0, 7500));
        assert!(warm.r() > warm.b(), "warm white should have higher red than blue");
        assert!(cool.b() >= cool.r(), "cool white should have higher/equal blue than red");
    }

    #[test]
    fn zone_frame_to_colors_preserves_all_60_zones() {
        let frame = ZoneFrame::from_fn(|idx, _| {
            Hsbk::from_normalized((idx as f32) * 6.0, 1.0, 1.0, 3500)
        });
        let colors = zone_frame_to_colors(&frame);
        assert_eq!(colors.len(), ZONE_COUNT);
        assert_eq!(colors[0], Color32::from_rgb(255, 0, 0));
        assert_ne!(colors[20], colors[0]);
    }
}
