//! Palette and the colour maths the animations lean on.
//!
//! Everything is truecolor RGB so gradients and fades interpolate smoothly; a
//! 256-colour terminal will quantise them, which degrades but does not break.

use ratatui::style::Color;

pub const BG: Color = Color::Rgb(14, 12, 10);
pub const SURFACE: Color = Color::Rgb(28, 24, 18);
pub const SEL: Color = Color::Rgb(58, 44, 14);
pub const TEXT: Color = Color::Rgb(226, 220, 208);
pub const MUTED: Color = Color::Rgb(122, 112, 96);
pub const BORDER: Color = Color::Rgb(64, 56, 44);

pub const AMBER: Color = Color::Rgb(255, 176, 0);
pub const AMBER_DIM: Color = Color::Rgb(158, 108, 0);
pub const GREEN: Color = Color::Rgb(126, 200, 116);
pub const YELLOW: Color = Color::Rgb(232, 184, 64);
pub const RED: Color = Color::Rgb(226, 92, 76);

fn rgb(c: Color) -> (f32, f32, f32) {
    match c {
        Color::Rgb(r, g, b) => (r as f32, g as f32, b as f32),
        _ => (128.0, 128.0, 128.0),
    }
}

/// Linear blend between two colours. `t` is clamped to 0..=1.
pub fn lerp(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let (ar, ag, ab) = rgb(a);
    let (br, bg, bb) = rgb(b);
    Color::Rgb(
        (ar + (br - ar) * t) as u8,
        (ag + (bg - ag) * t) as u8,
        (ab + (bb - ab) * t) as u8,
    )
}

/// Load colour: green below 70%, amber to 90%, red past it — blended, not stepped,
/// so a climbing gauge shifts hue continuously instead of snapping between bands.
pub fn load(ratio: f64) -> Color {
    let r = ratio.clamp(0.0, 1.0) as f32;
    if r < 0.7 {
        lerp(GREEN, YELLOW, r / 0.7)
    } else {
        lerp(YELLOW, RED, (r - 0.7) / 0.3)
    }
}

/// Ease-out curve for the gauge chase and the splash fade.
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t) * (1.0 - t) * (1.0 - t)
}

/// Distinct hues for chart series. Lerping one hue across VMs made adjacent
/// lines indistinguishable, which is the whole point of a legend.
pub const SERIES: [Color; 6] = [
    Color::Rgb(255, 176, 0),   // amber
    Color::Rgb(96, 176, 232),  // blue
    Color::Rgb(126, 200, 116), // green
    Color::Rgb(214, 122, 232), // violet
    Color::Rgb(232, 148, 88),  // orange
    Color::Rgb(112, 208, 196), // teal
];
