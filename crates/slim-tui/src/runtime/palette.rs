use super::*;

#[derive(Clone)]
pub(crate) struct Palette {
    pub(super) background: Style,
    pub(super) surface: Style,
    pub(super) surface_alt: Style,
    pub(super) composer_bg: Style,
    pub(super) sheet_surface: Style,
    pub(super) sheet_selected: Style,
    pub(super) text: Style,
    pub(super) user_text: Style,
    pub(super) muted: Style,
    pub(super) secondary: Style,
    pub(super) assistant: Style,
    pub(super) assistant_bold: Style,
    pub(super) accent: Style,
    pub(super) accent_bold: Style,
    /// Selection arrow accent; sparks briefly on focus movement.
    pub(super) focus_accent: Style,
    /// Top hairline of bottom-docked sheets; settles from accent to border.
    pub(super) sheet_top_rule: Style,
    /// Thought rows and the Plan mode (violet).
    pub(super) reasoning: Style,
    /// The older of the two preview rows: one step back toward the surface.
    pub(super) reasoning_dim: Style,
    /// The last output line of a running command, a step quieter than the
    /// clock it follows.
    pub(super) tail: Style,
    pub(super) heading: Style,
    pub(super) h1: Style,
    pub(super) link: Style,
    pub(super) quote: Style,
    pub(super) tool: Style,
    pub(super) inline_code: Style,
    pub(super) code_block: Style,
    pub(super) code_rail: Style,
    pub(super) code_label: Style,
    pub(super) diff_add: Style,
    pub(super) diff_remove: Style,
    pub(super) diff_add_bg: Style,
    pub(super) diff_remove_bg: Style,
    pub(super) warning: Style,
    pub(super) error: Style,
    pub(super) success: Style,
    pub(super) border: Style,
    pub(super) border_focus: Style,
    pub(super) scrollbar_track: Style,
    pub(super) scrollbar_thumb: Style,
    pub(super) selection: Color,
    pub(super) menu_selected: Style,
    /// Applied over everything behind a centered modal; keeps backgrounds.
    pub(super) backdrop: Style,
    /// The backdrop while its modal is still arriving: lighter than the
    /// resting one, settling toward it. Only used at depths with shades.
    pub(super) backdrop_entrance: [Style; BACKDROP_ENTRANCE_STEPS as usize],
}

impl Palette {
    pub(crate) fn of(capabilities: Capabilities) -> Self {
        let theme = resolve_theme(capabilities);
        let color = |rgb: (u8, u8, u8)| {
            if capabilities.color_depth == ColorDepth::None {
                Color::Reset
            } else {
                to_terminal_color(capabilities.color_depth, rgb)
            }
        };
        let base = Style::default();
        let menu_selected_bg = if capabilities.color_depth == ColorDepth::Ansi16 {
            // #2A2A2A and the modal #181818 both quantize to Black in the
            // legacy 16-color palette; DarkGray preserves the focus contrast.
            Color::DarkGray
        } else {
            color(MENU_SELECTION_BG)
        };
        let reasoning_dim_rgb = mix_rgb(theme.reasoning_accent, theme.background, 0.25);
        Palette {
            background: base.bg(color(theme.background)),
            surface: base.bg(color(theme.surface)),
            surface_alt: base.bg(color(theme.surface_alt)),
            composer_bg: base.bg(color(theme.composer_bg)),
            sheet_surface: match capabilities.color_depth {
                ColorDepth::TrueColor => base.bg(color(crate::theme::SHEET_SURFACE_BG)),
                ColorDepth::Ansi256 => base.bg(Color::Indexed(232)),
                ColorDepth::Ansi16 | ColorDepth::None => base.bg(color(theme.background)),
            },
            sheet_selected: match capabilities.color_depth {
                ColorDepth::TrueColor => base.bg(color(crate::theme::SHEET_SELECTION_WASH)),
                ColorDepth::Ansi256 => base.bg(Color::Indexed(234)),
                ColorDepth::Ansi16 => base.bg(Color::DarkGray),
                ColorDepth::None => Style::default(),
            },
            text: base.fg(color(theme.foreground)),
            user_text: if matches!(
                capabilities.color_depth,
                ColorDepth::TrueColor | ColorDepth::Ansi256
            ) {
                base.fg(color(crate::theme::USER_TEXT_FG))
            } else {
                base.fg(color(theme.foreground))
            },
            muted: base.fg(color(theme.muted)),
            secondary: base.fg(color(theme.secondary_text)),
            assistant: base.fg(color(theme.assistant_accent)),
            assistant_bold: base
                .fg(color(theme.assistant_accent))
                .add_modifier(Modifier::BOLD),
            accent: base.fg(color(theme.accent)),
            accent_bold: base.fg(color(theme.accent)).add_modifier(Modifier::BOLD),
            focus_accent: base.fg(color(theme.accent)).add_modifier(Modifier::BOLD),
            sheet_top_rule: match capabilities.color_depth {
                ColorDepth::TrueColor | ColorDepth::Ansi256 => {
                    base.fg(color(crate::theme::SHEET_TOP_RULE_REST))
                }
                ColorDepth::Ansi16 => base.fg(Color::DarkGray),
                ColorDepth::None => base.fg(Color::Reset),
            },
            reasoning: base.fg(color(theme.reasoning_accent)),
            reasoning_dim: match capabilities.color_depth {
                ColorDepth::TrueColor | ColorDepth::Ansi256 => base.fg(color(reasoning_dim_rgb)),
                // Quantized depths cannot hold an in-between shade.
                ColorDepth::Ansi16 | ColorDepth::None => base
                    .fg(color(theme.reasoning_accent))
                    .add_modifier(Modifier::DIM),
            },
            tail: base.fg(color(theme.muted)),
            heading: base
                .fg(color(theme.heading_accent))
                .add_modifier(Modifier::BOLD),
            // H1 is set apart from H2 by underline rather than hue.
            h1: base
                .fg(color(theme.heading_accent))
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            link: base.fg(color(theme.link_accent)),
            quote: base.fg(color(theme.secondary_text)),
            tool: base.fg(color(theme.tool_accent)),
            // Inline code reads at the full tone of the prose around it and is
            // told apart by a chip a step above the code surface, which alone
            // sits too close to the transcript. ANSI16/no-color have no such
            // step (it collapses to Black), so there the tone carries it.
            inline_code: if capabilities.color_depth == ColorDepth::TrueColor {
                base.fg(color(crate::theme::INLINE_CODE_FG))
                    .bg(color(crate::theme::INLINE_CODE_BG))
            } else if matches!(
                capabilities.color_depth,
                ColorDepth::Ansi16 | ColorDepth::None
            ) {
                base.fg(color(theme.tool_accent))
            } else {
                base.fg(color(theme.foreground)).bg(color(mix_rgb(
                    theme.code_bg,
                    theme.foreground,
                    0.10,
                )))
            },
            code_block: base.fg(color(theme.foreground)).bg(color(theme.code_bg)),
            code_rail: base.fg(color(theme.code_rail)),
            // Without color the tag is told from a line of code by weight.
            code_label: if capabilities.color_depth == ColorDepth::None {
                base.fg(color(theme.muted)).add_modifier(Modifier::DIM)
            } else {
                base.fg(color(theme.muted)).add_modifier(Modifier::ITALIC)
            },
            diff_add: base.fg(color(theme.diff_add)),
            diff_remove: base.fg(color(theme.diff_remove)),
            diff_add_bg: base.bg(color(theme.diff_add_bg)),
            diff_remove_bg: base.bg(color(theme.diff_remove_bg)),
            warning: base.fg(color(theme.warning)),
            error: base.fg(color(theme.error)),
            success: base.fg(color(theme.success)),
            border: base.fg(color(theme.border)),
            border_focus: base.fg(color(theme.border_focus)),
            scrollbar_track: base.fg(color(theme.scrollbar_track)),
            scrollbar_thumb: base.fg(color(theme.scrollbar_thumb)),
            selection: color(theme.selection),
            menu_selected: base.bg(menu_selected_bg),
            backdrop: if capabilities.color_depth == ColorDepth::None {
                base.add_modifier(Modifier::DIM)
            } else {
                base.fg(color(theme.backdrop))
            },
            backdrop_entrance: BACKDROP_ENTRANCE_LIFT
                .map(|lift| base.fg(color(mix_rgb(theme.backdrop, theme.foreground, lift)))),
        }
    }
}
