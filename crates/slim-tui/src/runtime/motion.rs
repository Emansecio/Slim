use std::f32::consts::PI;

use ratatui::style::Color;
use unicode_width::UnicodeWidthChar;

use super::*;
use crate::theme::{color_to_rgb, mix_rgb};

/// Full shimmer period at 20 fps (50 ms/frame): 2.0 s total with a calm pause.
const SHIMMER_CYCLE_FRAMES: u64 = 40;
/// Active sweep frames inside each cycle; remaining frames rest quietly.
const SHIMMER_SWEEP_FRAMES: f32 = 28.0;
const SHIMMER_HALF_WIDTH: f32 = 4.0;
const SHIMMER_MAX_LIFT: f32 = 0.62;
const WARM_WHITE: (u8, u8, u8) = (0xFA, 0xF8, 0xF2);

/// Breathing pulse period at 20 fps (1.2 s).
const PULSE_PERIOD_FRAMES: u64 = 24;

/// Sheet top hairline entrance duration (ms).
pub(super) const SHEET_ENTRANCE_MS: u64 = 200;
pub(super) const SHEET_ENTRANCE_STEP_MS: u64 = 50;

/// Smoothstep easing from 1.0 (start) down to 0.0 (end).
fn smoothstep_remaining(elapsed_ms: u64, duration_ms: u64) -> f32 {
    if elapsed_ms >= duration_ms || duration_ms == 0 {
        return 0.0;
    }
    let t = (elapsed_ms as f32 / duration_ms as f32).clamp(0.0, 1.0);
    (1.0 - t * t * (3.0 - 2.0 * t)).clamp(0.0, 1.0)
}

fn supports_shades(capabilities: Capabilities) -> bool {
    !capabilities.reduced_motion
        && matches!(
            capabilities.color_depth,
            ColorDepth::TrueColor | ColorDepth::Ansi256
        )
}

pub(super) fn shimmer_color(
    base: Color,
    depth: ColorDepth,
    col: usize,
    len: usize,
    frame: u64,
) -> Option<Color> {
    if !matches!(depth, ColorDepth::TrueColor | ColorDepth::Ansi256) || len == 0 {
        return None;
    }
    let phase = (frame % SHIMMER_CYCLE_FRAMES) as f32;
    if phase >= SHIMMER_SWEEP_FRAMES {
        return None;
    }
    let progress = phase / SHIMMER_SWEEP_FRAMES;
    let center = -SHIMMER_HALF_WIDTH + progress * (len as f32 + SHIMMER_HALF_WIDTH * 2.0);
    let dist = (col as f32 - center).abs();
    if dist >= SHIMMER_HALF_WIDTH {
        return None;
    }
    let bell = 0.5 * (1.0 + (PI * dist / SHIMMER_HALF_WIDTH).cos());
    let base_rgb = color_to_rgb(base)?;
    Some(to_terminal_color(
        depth,
        mix_rgb(base_rgb, WARM_WHITE, bell * SHIMMER_MAX_LIFT),
    ))
}

pub(super) fn shimmer_spans(
    text: &str,
    base: Style,
    frame: u64,
    capabilities: Capabilities,
) -> Vec<Span<'static>> {
    if !supports_shades(capabilities) || text.is_empty() {
        return vec![Span::styled(text.to_owned(), base)];
    }
    let Some(base_fg) = base.fg else {
        return vec![Span::styled(text.to_owned(), base)];
    };
    let len = text.chars().filter_map(UnicodeWidthChar::width).sum::<usize>();
    if len == 0 {
        return vec![Span::styled(text.to_owned(), base)];
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_style: Option<Style> = None;
    let mut col = 0usize;
    for ch in text.chars() {
        let style = shimmer_color(base_fg, capabilities.color_depth, col, len, frame)
            .map_or(base, |fg| base.fg(fg));
        match run_style {
            Some(current) if current == style => run.push(ch),
            Some(current) => {
                spans.push(Span::styled(std::mem::take(&mut run), current));
                run.push(ch);
                run_style = Some(style);
            }
            None => {
                run.push(ch);
                run_style = Some(style);
            }
        }
        col += UnicodeWidthChar::width(ch).unwrap_or(0);
    }
    if let Some(style) = run_style {
        if !run.is_empty() {
            spans.push(Span::styled(run, style));
        }
    }
    spans
}

pub(super) fn apply_buffer_shimmer(
    buf: &mut ratatui::buffer::Buffer,
    x: u16,
    y: u16,
    len: u16,
    base_fg: Color,
    frame: u64,
    capabilities: Capabilities,
) {
    if !supports_shades(capabilities) || len == 0 {
        return;
    }
    let area = buf.area;
    if y < area.top() || y >= area.bottom() {
        return;
    }
    let width = usize::from(len);
    for offset in 0..len {
        let cell_x = x.saturating_add(offset);
        if cell_x >= area.right() {
            break;
        }
        if let Some(fg) = shimmer_color(
            base_fg,
            capabilities.color_depth,
            usize::from(offset),
            width,
            frame,
        ) {
            buf[(cell_x, y)].set_fg(fg);
        }
    }
}

pub(super) fn pulse_amount(frame: u64) -> f32 {
    let phase = (frame % PULSE_PERIOD_FRAMES) as f32 / PULSE_PERIOD_FRAMES as f32;
    0.5 * (1.0 - (2.0 * PI * phase).cos())
}

pub(super) fn pulse_style(
    base: Style,
    frame: u64,
    max_lift: f32,
    capabilities: Capabilities,
) -> Style {
    if !supports_shades(capabilities) {
        return base;
    }
    let lift = pulse_amount(frame) * max_lift;
    base.fg
        .and_then(color_to_rgb)
        .map_or(base, |rgb| {
            base.fg(to_terminal_color(
                capabilities.color_depth,
                mix_rgb(rgb, WARM_WHITE, lift),
            ))
        })
}

pub(super) fn streaming_caret_style(
    base: Style,
    muted: Style,
    frame: u64,
    stalled: bool,
    capabilities: Capabilities,
) -> Option<Style> {
    if capabilities.reduced_motion {
        return None;
    }
    if stalled {
        if matches!(
            capabilities.color_depth,
            ColorDepth::TrueColor | ColorDepth::Ansi256
        ) {
            // Calm 2.4s breathing pulse (48 frames at 20 fps) with 0.12 lift.
            let phase = (frame % 48) as f32 / 48.0;
            let t = 0.5 * (1.0 - (2.0 * PI * phase).cos()) * 0.12;
            if let (Some(muted_rgb), Some(base_rgb)) = (
                muted.fg.and_then(color_to_rgb),
                base.fg.and_then(color_to_rgb),
            ) {
                return Some(muted.fg(to_terminal_color(
                    capabilities.color_depth,
                    mix_rgb(muted_rgb, base_rgb, t),
                )));
            }
        }
        return Some(muted);
    }
    if matches!(
        capabilities.color_depth,
        ColorDepth::TrueColor | ColorDepth::Ansi256
    ) {
        let t = pulse_amount(frame);
        let Some(muted_rgb) = muted.fg.and_then(color_to_rgb) else {
            return Some(base);
        };
        let Some(base_rgb) = base.fg.and_then(color_to_rgb) else {
            return Some(base);
        };
        let peak_rgb = mix_rgb(base_rgb, WARM_WHITE, 0.25);
        return Some(
            base.fg(to_terminal_color(
                capabilities.color_depth,
                mix_rgb(muted_rgb, peak_rgb, t),
            )),
        );
    }
    // Ansi16 / None: crisp 500 ms blink at 20 fps (10 frames on, 10 frames off).
    if (frame / CARET_BLINK_FRAMES).is_multiple_of(2) {
        Some(base)
    } else {
        None
    }
}

pub(super) fn focus_accent_style(
    base: Style,
    focus_at_ms: Option<u64>,
    now_ms: u64,
    capabilities: Capabilities,
) -> Style {
    if !supports_shades(capabilities) {
        return base;
    }
    let Some(at_ms) = focus_at_ms else {
        return base;
    };
    let remaining = smoothstep_remaining(now_ms.saturating_sub(at_ms), MENU_FOCUS_FLASH_MS);
    if remaining <= 0.0 {
        return base;
    }
    base.fg
        .and_then(color_to_rgb)
        .map_or(base, |rgb| {
            base.fg(to_terminal_color(
                capabilities.color_depth,
                mix_rgb(rgb, WARM_WHITE, remaining * 0.50),
            ))
        })
}

pub(super) fn sheet_rule_style(
    border: Style,
    accent: Style,
    opened_ms: Option<u64>,
    now_ms: u64,
    capabilities: Capabilities,
) -> Style {
    if !supports_shades(capabilities) {
        return border;
    }
    let Some(at_ms) = opened_ms else {
        return border;
    };
    let remaining = smoothstep_remaining(now_ms.saturating_sub(at_ms), SHEET_ENTRANCE_MS);
    if remaining <= 0.0 {
        return border;
    }
    let (Some(border_rgb), Some(accent_rgb)) = (
        border.fg.and_then(color_to_rgb),
        accent.fg.and_then(color_to_rgb),
    ) else {
        return border;
    };
    border.fg(to_terminal_color(
        capabilities.color_depth,
        mix_rgb(border_rgb, accent_rgb, remaining),
    ))
}

pub(super) fn answer_settle_style(
    base: Style,
    ended_ms: Option<u64>,
    now_ms: u64,
    capabilities: Capabilities,
) -> Style {
    if !supports_shades(capabilities) {
        return base;
    }
    let Some(at_ms) = ended_ms else {
        return base;
    };
    let remaining = smoothstep_remaining(now_ms.saturating_sub(at_ms), SHEET_ENTRANCE_MS);
    if remaining <= 0.0 {
        return base;
    }
    base.fg
        .and_then(color_to_rgb)
        .map_or(base, |rgb| {
            base.fg(to_terminal_color(
                capabilities.color_depth,
                mix_rgb(rgb, WARM_WHITE, remaining * 0.35),
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn truecolor() -> Capabilities {
        Capabilities {
            color_depth: ColorDepth::TrueColor,
            mouse: false,
            clipboard: false,
            images: false,
            reduced_motion: false,
        }
    }

    fn luma(color: Color) -> u32 {
        match color {
            Color::Rgb(r, g, b) => 2126 * u32::from(r) + 7152 * u32::from(g) + 722 * u32::from(b),
            other => panic!("expected Rgb, got {other:?}"),
        }
    }

    #[test]
    fn shimmer_lifts_during_sweep_and_rests_during_pause_or_reduced_motion() {
        let base_fg = Color::Rgb(0xA9, 0x9F, 0xD6);
        let base = Style::default().fg(base_fg);
        let lifted = (0..28)
            .filter_map(|frame| shimmer_color(base_fg, ColorDepth::TrueColor, 4, 8, frame))
            .max_by_key(|c| luma(*c))
            .expect("sweep should lift at least one frame");
        assert!(luma(lifted) > luma(base_fg));
        assert_eq!(shimmer_color(base_fg, ColorDepth::TrueColor, 4, 8, 30), None);
        assert_eq!(shimmer_color(base_fg, ColorDepth::None, 4, 8, 12), None);

        let reduced = Capabilities {
            reduced_motion: true,
            ..truecolor()
        };
        assert_eq!(
            shimmer_spans("Pensando", base, 12, reduced),
            vec![Span::styled("Pensando".to_owned(), base)]
        );
        assert_eq!(
            shimmer_spans(
                "Pensando",
                base,
                12,
                Capabilities {
                    color_depth: ColorDepth::None,
                    ..truecolor()
                }
            ),
            vec![Span::styled("Pensando".to_owned(), base)]
        );
    }

    #[test]
    fn pulse_amount_stays_bounded_in_unit_interval() {
        for frame in 0..48 {
            let v = pulse_amount(frame);
            assert!((0.0..=1.0).contains(&v), "frame={frame} v={v}");
        }
    }

    #[test]
    fn focus_accent_and_sheet_rule_settle_cleanly_at_window_end() {
        let caps = truecolor();
        let accent = Style::default().fg(Color::Rgb(0x8A, 0xAD, 0xD4));
        let border = Style::default().fg(Color::Rgb(0x3A, 0x3A, 0x3A));

        let fresh_focus = focus_accent_style(accent, Some(0), 0, caps);
        assert!(luma(fresh_focus.fg.unwrap()) > luma(accent.fg.unwrap()));
        assert_eq!(
            focus_accent_style(accent, Some(0), MENU_FOCUS_FLASH_MS, caps),
            accent
        );

        let fresh_rule = sheet_rule_style(border, accent, Some(0), 0, caps);
        assert_ne!(fresh_rule, border);
        assert_eq!(
            sheet_rule_style(border, accent, Some(0), SHEET_ENTRANCE_MS, caps),
            border
        );

        let reduced = Capabilities {
            reduced_motion: true,
            ..caps
        };
        assert_eq!(focus_accent_style(accent, Some(0), 0, reduced), accent);
        assert_eq!(sheet_rule_style(border, accent, Some(0), 0, reduced), border);
    }
}
