//! Custom Dark ("Obsidian Studio") and Light ("Daylight Studio") themes for Nadir.

use gpui_kit::component::scroll::ScrollbarMode;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, rgb, rgba};
use nadir_core::AppTheme;

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

fn hexa(value: u32) -> Hsla {
    rgba(value).into()
}

/// Apply Nadir's tailored Dark or Light palette and visible scrollbar policy to GPUI's global theme.
pub fn apply_nadir_theme(app_theme: AppTheme, cx: &mut App) {
    let mode = match app_theme {
        AppTheme::Dark => ThemeMode::Dark,
        AppTheme::Light => ThemeMode::Light,
    };
    Theme::change(mode, None, cx);

    Theme::update(cx, |theme| match app_theme {
        AppTheme::Dark => {
            // Deeper obsidian charcoal palette with crisp slate borders and electric sky accent.
            theme.colors.background = hex(0x090b10);
            theme.colors.foreground = hex(0xe8edf6);
            theme.colors.title_bar = hex(0x0b0e15);
            theme.colors.title_bar_border = hex(0x1b2232);
            theme.colors.secondary = hex(0x10141d);
            theme.colors.secondary_hover = hex(0x171d2a);
            theme.colors.secondary_active = hex(0x1d2434);
            theme.colors.secondary_foreground = hex(0xdbe3f0);
            theme.colors.muted = hex(0x141925);
            theme.colors.muted_foreground = hex(0x8895ad);
            theme.colors.border = hex(0x1e2536);
            theme.colors.input = hex(0x0c0f17);
            theme.colors.popover = hex(0x111622);
            theme.colors.popover_foreground = hex(0xe8edf6);
            theme.colors.sidebar = hex(0x0c1018);
            theme.colors.sidebar_border = hex(0x1b2232);
            theme.colors.accent = hex(0x182235);
            theme.colors.accent_foreground = hex(0xe8edf6);
            theme.colors.primary = hex(0x0ea5e9);
            theme.colors.primary_hover = hex(0x38bdf8);
            theme.colors.primary_active = hex(0x0284c7);
            theme.colors.primary_foreground = hex(0x04101a);
            theme.colors.button_primary = hex(0x0ea5e9);
            theme.colors.button_primary_hover = hex(0x38bdf8);
            theme.colors.button_primary_active = hex(0x0284c7);
            theme.colors.button_primary_foreground = hex(0x04101a);
            theme.colors.button = hex(0x151b28);
            theme.colors.button_hover = hex(0x1d2536);
            theme.colors.button_active = hex(0x252f44);
            theme.colors.button_foreground = hex(0xe2e8f4);
            theme.colors.danger = hex(0xdc2626);
            theme.colors.danger_hover = hex(0xef4444);
            theme.colors.danger_active = hex(0xb91c1c);
            theme.colors.danger_foreground = hex(0xffffff);
            theme.colors.button_danger = hex(0xdc2626);
            theme.colors.button_danger_hover = hex(0xef4444);
            theme.colors.button_danger_active = hex(0xb91c1c);
            theme.colors.button_danger_foreground = hex(0xffffff);
            theme.colors.slider_bar = hex(0x0ea5e9);
            theme.colors.slider_thumb = hex(0xe8edf6);
            theme.colors.switch = hex(0x232c40);
            theme.colors.switch_thumb = hex(0xe8edf6);
            theme.colors.scrollbar = hexa(0x00000000);
            theme.colors.scrollbar_thumb = hexa(0x475569aa);
            theme.colors.scrollbar_thumb_hover = hexa(0x64748bee);
            theme.colors.ring = hex(0x38bdf8);
            theme.colors.overlay = hexa(0x030508b8);
        }
        AppTheme::Light => {
            // Clean high-contrast studio light palette with soft slate surfaces.
            theme.colors.background = hex(0xf3f5f9);
            theme.colors.foreground = hex(0x0f172a);
            theme.colors.title_bar = hex(0xebeff6);
            theme.colors.title_bar_border = hex(0xd5dde9);
            theme.colors.secondary = hex(0xffffff);
            theme.colors.secondary_hover = hex(0xf1f5f9);
            theme.colors.secondary_active = hex(0xe2e8f0);
            theme.colors.secondary_foreground = hex(0x1e293b);
            theme.colors.muted = hex(0xe7ecf4);
            theme.colors.muted_foreground = hex(0x526076);
            theme.colors.border = hex(0xd4dce8);
            theme.colors.input = hex(0xffffff);
            theme.colors.popover = hex(0xffffff);
            theme.colors.popover_foreground = hex(0x0f172a);
            theme.colors.sidebar = hex(0xf8fafc);
            theme.colors.sidebar_border = hex(0xd5dde9);
            theme.colors.accent = hex(0xe0f2fe);
            theme.colors.accent_foreground = hex(0x0c4a6e);
            theme.colors.primary = hex(0x0284c7);
            theme.colors.primary_hover = hex(0x0369a1);
            theme.colors.primary_active = hex(0x075985);
            theme.colors.primary_foreground = hex(0xffffff);
            theme.colors.button_primary = hex(0x0284c7);
            theme.colors.button_primary_hover = hex(0x0369a1);
            theme.colors.button_primary_active = hex(0x075985);
            theme.colors.button_primary_foreground = hex(0xffffff);
            theme.colors.button = hex(0xffffff);
            theme.colors.button_hover = hex(0xf1f5f9);
            theme.colors.button_active = hex(0xe2e8f0);
            theme.colors.button_foreground = hex(0x0f172a);
            theme.colors.danger = hex(0xdc2626);
            theme.colors.danger_hover = hex(0xb91c1c);
            theme.colors.danger_active = hex(0x991b1b);
            theme.colors.danger_foreground = hex(0xffffff);
            theme.colors.button_danger = hex(0xdc2626);
            theme.colors.button_danger_hover = hex(0xb91c1c);
            theme.colors.button_danger_active = hex(0x991b1b);
            theme.colors.button_danger_foreground = hex(0xffffff);
            theme.colors.slider_bar = hex(0x0284c7);
            theme.colors.slider_thumb = hex(0x0284c7);
            theme.colors.switch = hex(0xcbd5e1);
            theme.colors.switch_thumb = hex(0xffffff);
            theme.colors.scrollbar = hexa(0x00000000);
            theme.colors.scrollbar_thumb = hexa(0x94a3b8b8);
            theme.colors.scrollbar_thumb_hover = hexa(0x64748bf0);
            theme.colors.ring = hex(0x0284c7);
            theme.colors.overlay = hexa(0x0f172a66);
        }
    });

    // Always render visible scrollbars so users can see scroll position at a glance.
    Theme::set_scrollbar_mode(ScrollbarMode::Always, cx);
}
