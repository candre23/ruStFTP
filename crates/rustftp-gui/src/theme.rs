use egui::{Color32, CornerRadius, FontFamily, FontId, Pos2, Rect, Stroke, TextStyle, Visuals};
use rustftp_core::ThemeMode;

#[derive(Clone, Copy)]
pub struct ThemePalette {
    pub window_bg: Color32,
    pub surface_bg: Color32,
    pub alt_bg: Color32,
    pub text: Color32,
    pub border: Color32,
    pub accent: Color32,
    pub selection: Color32,
    pub running_bar: Color32,
    pub complete_bar: Color32,
    pub failed_bar: Color32,
    pub inactive_bar: Color32,
    pub folder_fill: Color32,
    pub folder_stroke: Color32,
    pub file_fill: Color32,
    pub file_stroke: Color32,
}

pub fn palette(mode: ThemeMode) -> ThemePalette {
    match mode {
        ThemeMode::Light => ThemePalette {
            window_bg: Color32::from_rgb(0xf5, 0xf7, 0xfb),
            surface_bg: Color32::from_rgb(0xff, 0xff, 0xff),
            alt_bg: Color32::from_rgb(0xf6, 0xf9, 0xfc),
            text: Color32::from_rgb(0x1f, 0x2c, 0x3f),
            border: Color32::from_rgb(0xd4, 0xde, 0xea),
            accent: Color32::from_rgb(0x25, 0x78, 0xc5),
            selection: Color32::from_rgb(0xd4, 0xe7, 0xfd),
            running_bar: Color32::from_rgb(0xcd, 0xee, 0xdb),
            complete_bar: Color32::from_rgb(0xd9, 0xea, 0xfc),
            failed_bar: Color32::from_rgb(0xff, 0xe2, 0xe3),
            inactive_bar: Color32::from_rgb(0xf0, 0xf3, 0xf8),
            folder_fill: Color32::from_rgb(0xf6, 0xc8, 0x52),
            folder_stroke: Color32::from_rgb(0xc7, 0x92, 0x1e),
            file_fill: Color32::from_rgb(0xf8, 0xfa, 0xfc),
            file_stroke: Color32::from_rgb(0x88, 0x98, 0xae),
        },
        ThemeMode::Dark => ThemePalette {
            window_bg: Color32::from_rgb(0x14, 0x1c, 0x28),
            surface_bg: Color32::from_rgb(0x1b, 0x26, 0x35),
            alt_bg: Color32::from_rgb(0x20, 0x2d, 0x3d),
            text: Color32::from_rgb(0xeb, 0xf0, 0xf7),
            border: Color32::from_rgb(0x33, 0x46, 0x5b),
            accent: Color32::from_rgb(0x4e, 0xa3, 0xe8),
            selection: Color32::from_rgb(0x29, 0x49, 0x67),
            running_bar: Color32::from_rgb(0x27, 0x63, 0x4d),
            complete_bar: Color32::from_rgb(0x24, 0x4a, 0x73),
            failed_bar: Color32::from_rgb(0x6e, 0x33, 0x41),
            inactive_bar: Color32::from_rgb(0x30, 0x3c, 0x4c),
            folder_fill: Color32::from_rgb(0xe8, 0xb9, 0x49),
            folder_stroke: Color32::from_rgb(0xb8, 0x86, 0x1b),
            file_fill: Color32::from_rgb(0x29, 0x37, 0x4a),
            file_stroke: Color32::from_rgb(0x8b, 0x9d, 0xb5),
        },
    }
}

pub fn apply_theme(ctx: &egui::Context, mode: ThemeMode) {
    let p = palette(mode);
    let (egui_theme, pref) = match mode {
        ThemeMode::Light => (egui::Theme::Light, egui::ThemePreference::Light),
        ThemeMode::Dark => (egui::Theme::Dark, egui::ThemePreference::Dark),
    };
    ctx.set_theme(egui_theme);
    ctx.options_mut(|o| o.theme_preference = pref);

    let mut visuals = match mode {
        ThemeMode::Light => Visuals::light(),
        ThemeMode::Dark => Visuals::dark(),
    };
    visuals.panel_fill = p.window_bg;
    visuals.window_fill = p.window_bg;
    visuals.extreme_bg_color = p.surface_bg;
    visuals.faint_bg_color = p.alt_bg;
    visuals.selection.bg_fill = p.selection;
    visuals.selection.stroke = Stroke::new(1.0_f32, p.accent);
    visuals.widgets.noninteractive.bg_fill = p.surface_bg;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.inactive.bg_fill = p.surface_bg;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(5);
    visuals.widgets.hovered.bg_fill = p.selection;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(5);
    visuals.widgets.active.bg_fill = p.selection;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, p.accent);
    visuals.widgets.active.corner_radius = CornerRadius::same(5);
    visuals.window_corner_radius = CornerRadius::same(7);
    ctx.set_visuals_of(egui_theme, visuals);

    ctx.style_mut_of(egui_theme, |style| {
        // Prevent plain labels from turning into I-beam text selectors and stealing row clicks.
        style.interaction.selectable_labels = false;

        // Crisp, readable desktop typography & breathing room.
        style.text_styles.insert(
            TextStyle::Body,
            FontId::new(14.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(14.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(12.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::new(13.5, FontFamily::Monospace),
        );
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(17.5, FontFamily::Proportional),
        );

        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.interact_size.y = 26.0;
    });
}

/// Paint a crisp vector folder or file icon (avoids missing emoji glyphs in default fonts).
pub fn paint_entry_icon(ui: &mut egui::Ui, is_dir: bool, p: ThemePalette) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
    let painter = ui.painter();
    if is_dir {
        let tab = Rect::from_min_max(
            Pos2::new(rect.left() + 1.0, rect.top() + 3.0),
            Pos2::new(rect.left() + 8.5, rect.top() + 7.5),
        );
        let body = Rect::from_min_max(
            Pos2::new(rect.left() + 1.0, rect.top() + 5.5),
            Pos2::new(rect.right() - 1.0, rect.bottom() - 2.0),
        );
        painter.rect_filled(tab, 2.0, p.folder_fill);
        painter.rect_stroke(tab, 2.0, Stroke::new(1.0_f32, p.folder_stroke), egui::StrokeKind::Inside);
        painter.rect_filled(body, 2.0, p.folder_fill);
        painter.rect_stroke(body, 2.0, Stroke::new(1.0_f32, p.folder_stroke), egui::StrokeKind::Inside);
    } else {
        let page = Rect::from_min_max(
            Pos2::new(rect.left() + 3.0, rect.top() + 1.5),
            Pos2::new(rect.right() - 3.0, rect.bottom() - 1.5),
        );
        painter.rect_filled(page, 2.0, p.file_fill);
        painter.rect_stroke(page, 2.0, Stroke::new(1.0_f32, p.file_stroke), egui::StrokeKind::Inside);
        // Subtle horizontal text lines on the document icon
        let line_color = p.file_stroke;
        for y_off in [6.5_f32, 9.5_f32, 12.5_f32] {
            painter.line_segment(
                [
                    Pos2::new(page.left() + 2.5, page.top() + y_off),
                    Pos2::new(page.right() - 2.5, page.top() + y_off),
                ],
                Stroke::new(1.0_f32, line_color),
            );
        }
    }
}
