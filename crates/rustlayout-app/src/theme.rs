// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Signal Forge v2 color palette and `egui` theme configuration (dark + light modes).

use egui::{Color32, CornerRadius, Stroke, Style, Visuals};

/// Signal Forge v2 deep ink canvas `#0B121B`.
pub const SF_INK: Color32 = Color32::from_rgb(0x0B, 0x12, 0x1B);
/// Signal Forge v2 elevated panel `#121D2A`.
pub const SF_PANEL: Color32 = Color32::from_rgb(0x12, 0x1D, 0x2A);
/// Signal Forge v2 subtle surface `#172536`.
pub const SF_SURFACE: Color32 = Color32::from_rgb(0x17, 0x25, 0x36);
/// Signal Forge v2 border stroke `#273C4F`.
pub const SF_BORDER: Color32 = Color32::from_rgb(0x27, 0x3C, 0x4F);
/// Signal Forge v2 crisp warm paper text `#F5F2EA`.
pub const SF_PAPER: Color32 = Color32::from_rgb(0xF5, 0xF2, 0xEA);
/// Signal Forge v2 primary copper accent `#F08A4B`.
pub const SF_COPPER: Color32 = Color32::from_rgb(0xF0, 0x8A, 0x4B);
/// Signal Forge v2 secondary mint accent `#4ADBC0`.
pub const SF_MINT: Color32 = Color32::from_rgb(0x4A, 0xDB, 0xC0);
/// Signal Forge v2 muted slate label `#9EB1C0`.
pub const SF_SLATE: Color32 = Color32::from_rgb(0x9E, 0xB1, 0xC0);
/// Signal Forge amber (ECO / pending-review banners).
pub const SF_AMBER: Color32 = Color32::from_rgb(0xF2, 0xB5, 0x44);

/// Applies the Signal Forge v2 dark or light CAD theme to `ctx`.
pub fn apply_theme(ctx: &egui::Context, dark: bool) {
    let mut style = Style::default();
    style.spacing.item_spacing = egui::vec2(6.0, 4.0);
    style.spacing.window_margin = egui::Margin::same(8);
    style.spacing.button_padding = egui::vec2(7.0, 3.0);

    let mut visuals = if dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };

    if dark {
        visuals.panel_fill = SF_PANEL;
        visuals.window_fill = SF_PANEL;
        visuals.extreme_bg_color = SF_INK;
        visuals.faint_bg_color = SF_SURFACE;
        visuals.code_bg_color = SF_INK;
        visuals.override_text_color = Some(SF_PAPER);
        visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0xF0, 0x8A, 0x4B, 64);
        visuals.selection.stroke = Stroke::new(1.0, SF_COPPER);
        visuals.hyperlink_color = SF_MINT;
        visuals.warn_fg_color = SF_COPPER;

        visuals.widgets.noninteractive.bg_fill = SF_PANEL;
        visuals.widgets.noninteractive.weak_bg_fill = SF_PANEL;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, SF_BORDER);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, SF_SLATE);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(4);

        visuals.widgets.inactive.bg_fill = SF_SURFACE;
        visuals.widgets.inactive.weak_bg_fill = SF_SURFACE;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, SF_BORDER);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, SF_PAPER);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(4);

        visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x1E, 0x31, 0x46);
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x1E, 0x31, 0x46);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, SF_COPPER);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, SF_PAPER);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(4);

        visuals.widgets.active.bg_fill = Color32::from_rgb(0x28, 0x41, 0x5B);
        visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x28, 0x41, 0x5B);
        visuals.widgets.active.bg_stroke = Stroke::new(1.2, SF_MINT);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, SF_PAPER);
        visuals.widgets.active.corner_radius = CornerRadius::same(4);

        visuals.window_stroke = Stroke::new(1.0, SF_BORDER);
    } else {
        visuals.panel_fill = Color32::from_rgb(0xF6, 0xF4, 0xEE);
        visuals.window_fill = Color32::from_rgb(0xFA, 0xF8, 0xF3);
        visuals.extreme_bg_color = Color32::from_rgb(0xFF, 0xFF, 0xFF);
        visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0xF0, 0x8A, 0x4B, 72);
        visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(0xC8, 0x62, 0x24));
    }

    style.visuals = visuals;
    let theme = if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ctx.set_style_of(theme, style);
    ctx.set_theme(if dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
}

/// Builds a matching `egui_dock::Style` from the active `egui::Style`.
#[must_use]
pub fn dock_style(egui_style: &Style, dark: bool) -> egui_dock::Style {
    let mut style = egui_dock::Style::from_egui(egui_style);
    if dark {
        style.dock_area_padding = Some(egui::Margin::same(2));
        style.tab_bar.bg_fill = SF_INK;
        style.tab_bar.hline_color = SF_BORDER;
        style.tab.active.bg_fill = SF_PANEL;
        style.tab.active.text_color = SF_PAPER;
        style.tab.active.outline_color = SF_BORDER;
        style.tab.focused.bg_fill = SF_PANEL;
        style.tab.focused.text_color = SF_COPPER;
        style.tab.focused.outline_color = SF_COPPER;
        style.tab.inactive.bg_fill = SF_INK;
        style.tab.inactive.text_color = SF_SLATE;
        style.tab.tab_body.bg_fill = SF_PANEL;
        style.tab.tab_body.stroke = Stroke::new(1.0, SF_BORDER);
        style.separator.color_idle = SF_BORDER;
        style.separator.color_hovered = SF_COPPER;
        style.separator.color_dragged = SF_MINT;
    }
    style
}
