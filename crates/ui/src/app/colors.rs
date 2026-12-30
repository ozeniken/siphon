//! The colors of names in chat.

use siphon_shared::riffle::ChatColor;

/// The streamer's actual chat color as CSS: the exact RGB Twitch
/// reports for channels that picked one, or the stored generated color
/// (its own lightness/chroma) for channels that never did. Row bars and
/// the recording indicator wear this color; a shared lightness/chroma, as
/// [`chat_hue`]'s callers use, would make every channel the same swatch.
pub(super) fn chat_css_color(color: ChatColor) -> String {
    match color {
        ChatColor::Twitch(rgb) => format!(
            "rgb({},{},{})",
            (rgb >> 16) & 0xff,
            (rgb >> 8) & 0xff,
            rgb & 0xff
        ),
        ChatColor::Generated {
            lightness_milli,
            chroma_milli,
            hue,
        } => format!(
            "oklch({:.3} {:.3} {})",
            f32::from(lightness_milli) / 1000.0,
            f32::from(chroma_milli) / 1000.0,
            hue
        ),
    }
}

/// The colors Twitch gives chatters who never chose one.
const DEFAULT_CHAT_COLORS: [u32; 15] = [
    0x00ff_0000,
    0x0000_00ff,
    0x0000_8000,
    0x00b2_2222,
    0x00ff_7f50,
    0x009a_cd32,
    0x00ff_4500,
    0x002e_8b57,
    0x00da_a520,
    0x00d2_691e,
    0x005f_9ea0,
    0x001e_90ff,
    0x00ff_69b4,
    0x008a_2be2,
    0x0000_ff7f,
];

/// A chatter's name color as CSS, light enough to read on the dark dock. One
/// who has none gets a color that stays theirs.
pub(super) fn sender_css_color(color: Option<ChatColor>, login: &str) -> String {
    match color {
        Some(ChatColor::Twitch(rgb)) => readable_on_dark(rgb),
        Some(color) => chat_css_color(color),
        None => {
            let sum = login.bytes().fold(0_usize, |sum, byte| {
                sum.wrapping_mul(31) + usize::from(byte)
            });
            readable_on_dark(DEFAULT_CHAT_COLORS[sum % DEFAULT_CHAT_COLORS.len()])
        }
    }
}

/// Mixes a color with white until its contrast on the dock's background is
/// 4.5 to 1, what WCAG asks of text this size.
fn readable_on_dark(rgb: u32) -> String {
    /// The relative luminance the dock's background (`--panel`) has, about.
    const DOCK: f32 = 0.009;
    let mut channels = [16, 8, 0].map(|shift| ((rgb >> shift) & 0xff) as f32);
    for _ in 0..20 {
        let [red, green, blue] = channels.map(|value| {
            let value = value / 255.0;
            if value <= 0.040_45 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        });
        let luminance = blue.mul_add(0.0722, red.mul_add(0.2126, green * 0.7152));
        if (luminance + 0.05) / (DOCK + 0.05) >= 4.5 {
            break;
        }
        channels = channels.map(|value| (255.0 - value).mul_add(0.08, value));
    }
    let [red, green, blue] = channels.map(|value| value as u8);
    format!("rgb({red},{green},{blue})")
}

pub(super) fn chat_hue(color: ChatColor) -> f32 {
    match color {
        ChatColor::Generated { hue, .. } => f32::from(hue),
        ChatColor::Twitch(rgb) => rgb_hue(rgb),
    }
}

#[allow(clippy::cast_precision_loss)]
fn rgb_hue(rgb: u32) -> f32 {
    let r = ((rgb >> 16) & 0xff) as f32 / 255.0;
    let g = ((rgb >> 8) & 0xff) as f32 / 255.0;
    let b = (rgb & 0xff) as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    if delta <= 0.001 {
        return (rgb % 360) as f32;
    }
    let hue = if (max - r).abs() < f32::EPSILON {
        60.0 * (((g - b) / delta) % 6.0)
    } else if (max - g).abs() < f32::EPSILON {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    if hue < 0.0 { hue + 360.0 } else { hue }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn dark_names_are_lightened_until_they_read() {
        assert_eq!(readable_on_dark(0x0000_ff7f), "rgb(0,255,127)");
        assert_ne!(readable_on_dark(0x0000_00ff), "rgb(0,0,255)");
        assert_ne!(readable_on_dark(0x0000_0000), "rgb(0,0,0)");
        assert_eq!(
            sender_css_color(None, "moonpetal"),
            sender_css_color(None, "moonpetal")
        );
    }
}
