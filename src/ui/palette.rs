//! Color palette: calm greys with a blue accent instead of the library's pure black and white.

use gpui_component::ActiveTheme as _;
use gpui::{App, Hsla, Window, px, rgb};
use gpui_component::{Theme, ThemeMode, scroll::{ScrollbarMode, ScrollbarThumbStyle}};

/// Colors a connection can be marked with: name, on dark and on light. They are stored by position, counted from 1.
/// Chosen to be far apart; the clearest come first.
pub const TAGS: [(&str, u32, u32); 16] = [
    ("Red", 0xF44350, 0xD91E2E),
    ("Orange", 0xFF8A1F, 0xF07800),
    ("Yellow", 0xFFD93B, 0xD9B400),
    ("Green", 0x3FBF4F, 0x1F9A35),
    ("Cyan", 0x22CFE0, 0x00A9C4),
    ("Blue", 0x3D7BFF, 0x1F55E6),
    ("Purple", 0xA855FF, 0x8A2BE2),
    ("Pink", 0xFF8FCB, 0xFF70B8),
    ("Brown", 0xA0601E, 0x7A4310),
    ("Grey", 0xA3A3A3, 0x7D7D7D),
    ("Lime", 0x8CFF1A, 0x7ED600),
    ("Magenta", 0xD200A5, 0xB0008A),
    ("Pine", 0x2D7869, 0x0E5C4C),
    ("Mint", 0x96FFD2, 0x4FD6A0),
    ("Olive", 0xA5960F, 0x7F7400),
    ("Lavender", 0xB9AEFF, 0x9D92F0),
];

/// How many colors are offered at first. More of them would be harder to tell apart.
const FIRST_TAGS: usize = 8;

/// How many colors to offer: two more whenever all of them are taken.
pub fn offered_tags(taken: impl Fn(u8) -> bool) -> usize {
    let mut count = FIRST_TAGS;
    while count < TAGS.len() && (1..=count).all(|color| taken(color as u8)) {
        count += 2;
    }
    count
}

/// `None` for a connection without a color, or with one of a newer version.
pub fn tag(color: u8, cx: &App) -> Option<Hsla> {
    let (_, dark, light) = TAGS.get(usize::from(color).checked_sub(1)?)?;
    Some(rgb(if cx.theme().is_dark() { *dark } else { *light }).into())
}

pub fn apply(mode: ThemeMode, window: &mut Window, cx: &mut App) {
    Theme::change(mode, Some(window), cx);
    let c = |dark: u32, light: u32| -> Hsla { rgb(if mode.is_dark() { dark } else { light }).into() };
    Theme::update(cx, |theme| {
        theme.font_size = px(14.);
        // Always visible, so there is something to aim at.
        theme.scrollbar_mode = ScrollbarMode::Always;
        theme.mono_font_size = px(13.);
        let editor = &mut std::sync::Arc::make_mut(&mut theme.highlight_theme).style;
        editor.editor_background = Some(c(0x1E1F22, 0xFFFFFF));
        editor.editor_gutter_background = None;
        editor.editor_active_line = Some(c(0x26282E, 0xF5F8FE));
        editor.editor_line_number = Some(c(0x5A5D66, 0xAEB3C2));
        let t = &mut theme.colors;
        t.background = c(0x1E1F22, 0xFFFFFF);
        t.foreground = c(0xDFE1E5, 0x1F2023);
        t.muted_foreground = c(0x8C9099, 0x6C707E);
        t.border = c(0x393B40, 0xDCDEE3);
        for panel in [&mut t.sidebar, &mut t.title_bar, &mut t.status_bar, &mut t.tab_bar, &mut t.tab, &mut t.table_head] {
            *panel = c(0x2B2D30, 0xF7F8FA);
        }
        for line in [&mut t.sidebar_border, &mut t.title_bar_border, &mut t.status_bar_border, &mut t.table_row_border] {
            *line = c(0x393B40, 0xE4E6EB);
        }
        t.table_head_foreground = c(0xB4B8BF, 0x494B57);
        t.tab_active = c(0x1E1F22, 0xFFFFFF);
        t.table = c(0x1E1F22, 0xFFFFFF);
        t.table_even = c(0x232427, 0xF9FAFB);
        t.table_hover = c(0x2B2D30, 0xF0F2F5);
        t.list_hover = c(0x393B40, 0xEBECF0);
        t.popover = c(0x2B2D30, 0xFFFFFF);
        (t.primary, t.button_primary) = (c(0x3574F0, 0x3574F0), c(0x3574F0, 0x3574F0));
        (t.primary_hover, t.button_primary_hover) = (c(0x4682FA, 0x2F69DE), c(0x4682FA, 0x2F69DE));
        (t.primary_active, t.button_primary_active) = (c(0x2F69DE, 0x2B5FC9), c(0x2F69DE, 0x2B5FC9));
        (t.primary_foreground, t.button_primary_foreground) = (c(0xFFFFFF, 0xFFFFFF), c(0xFFFFFF, 0xFFFFFF));
        t.ring = c(0x3574F0, 0x3574F0);
        t.selection = c(0x214283, 0xA6D2FF);
        t.scrollbar_thumb = c(0x55585F, 0xC1C4CC);
        t.scrollbar_thumb_hover = c(0x7A7E87, 0x989CA7);
    });
    widen_scrollbars(cx);
}

/// The library's 6 px thumb is hard to grab. It has no setting for this, so its lower layer is adjusted,
/// which has to be repeated after every change of the theme.
fn widen_scrollbars(cx: &mut App) {
    let base = gpui_base::Theme::global_mut(cx);
    let wide = |style: ScrollbarThumbStyle| style.width(px(12.)).inset(px(2.)).radius(px(4.));
    let styles = base.scrollbar.styles().clone();
    let styles = styles.track(|s| s.width(px(16.))).thumb(wide).thumb_hover(wide).thumb_active(wide);
    base.scrollbar = base.scrollbar.clone().with_styles(styles);
}

#[cfg(test)]
mod tests {
    use super::offered_tags;

    #[test]
    fn two_more_colors_appear_when_all_are_taken() {
        let offered = |taken: u8| offered_tags(|color| color <= taken);
        assert_eq!([0, 7, 8, 9, 10, 16, 200].map(offered), [8, 8, 10, 10, 12, 16, 16]);
        assert_eq!(offered_tags(|color| color != 3), 8, "one is free");
    }
}
