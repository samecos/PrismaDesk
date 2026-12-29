//! Microsoft Windows App（Fluent Dark）深色视觉系统与通用自绘组件。
//!
//! 集中管理配色、圆角、导航栏选中指示条、状态胶囊徽标及 16:10 矢量桌面缩略图，
//! 不依赖任何外部位图资源，在 Retina / 高 DPI 显示器上保持完全锐利。

use egui::{
    Align2, Color32, CornerRadius, FontId, Margin, Pos2, Rect, RichText, Sense, Stroke, StrokeKind,
    Ui, Vec2,
};

/// 主内容区底色（Fluent Dark 层次 1）。
pub(super) const BG_APP: Color32 = Color32::from_rgb(0x18, 0x1A, 0x1F);
/// 左侧导航栏底色（Fluent Dark 层次 0，略深于内容区）。
pub(super) const BG_NAV: Color32 = Color32::from_rgb(0x12, 0x14, 0x18);
/// 卡片与分组表面色。
pub(super) const BG_CARD: Color32 = Color32::from_rgb(0x22, 0x26, 0x2E);
/// 卡片悬停表面色。
pub(super) const BG_CARD_HOVER: Color32 = Color32::from_rgb(0x29, 0x2E, 0x38);
/// 浮层、弹窗与连接栏抬升表面色。
pub(super) const BG_ELEVATED: Color32 = Color32::from_rgb(0x24, 0x29, 0x33);
/// 卡片缩略图顶部渐变色。
pub(super) const BG_PREVIEW_TOP: Color32 = Color32::from_rgb(0x13, 0x1A, 0x26);
/// 卡片缩略图底部渐变色。
pub(super) const BG_PREVIEW_BOTTOM: Color32 = Color32::from_rgb(0x1C, 0x2B, 0x3E);
/// 控件柔和填充底色。
pub(super) const BG_CONTROL: Color32 = Color32::from_rgb(0x2B, 0x30, 0x3A);
/// 控件悬停填充底色。
pub(super) const BG_CONTROL_HOVER: Color32 = Color32::from_rgb(0x34, 0x3A, 0x46);

/// 极细中性描边（等价 `from_rgba_unmultiplied(255, 255, 255, 22)`）。
pub(super) const BORDER_SUBTLE: Color32 = Color32::from_rgba_premultiplied(22, 22, 22, 22);
/// 卡片/控件悬停高亮描边（等价 `from_rgba_unmultiplied(76, 194, 255, 130)`）。
pub(super) const BORDER_HOVER: Color32 = Color32::from_rgba_premultiplied(39, 99, 130, 130);
/// Fluent 品牌主蓝（用于主操作按钮）。
pub(super) const ACCENT_BLUE: Color32 = Color32::from_rgb(0, 120, 212);
/// Fluent 品牌主蓝悬停态。
pub(super) const ACCENT_BLUE_HOVER: Color32 = Color32::from_rgb(20, 136, 226);
/// Fluent 浅亮蓝（用于导航指示条、焦点与链接）。
pub(super) const ACCENT_LIGHT: Color32 = Color32::from_rgb(76, 194, 255);

/// 在线 / 仅主控安全状态色。
pub(super) const STATUS_ONLINE: Color32 = Color32::from_rgb(92, 214, 141);
/// 警告 / 广播 / 允许被控提示色。
pub(super) const STATUS_WARN: Color32 = Color32::from_rgb(245, 192, 92);
/// 错误 / 断开 / 危险操作提示色。
pub(super) const STATUS_ERR: Color32 = Color32::from_rgb(248, 114, 114);

/// 主要正文文字色。
pub(super) const TEXT_PRIMARY: Color32 = Color32::from_rgb(238, 242, 247);
/// 次级描述文字色。
pub(super) const TEXT_SECONDARY: Color32 = Color32::from_rgb(162, 172, 188);
/// 弱化占位文字色。
pub(super) const TEXT_MUTED: Color32 = Color32::from_rgb(118, 128, 144);

/// 缩略图所呈现的设备视觉状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ThumbnailState {
    /// 已有活动远程会话正在运行。
    Connected,
    /// 局域网在线且可直连或发现。
    OnlineLan,
    /// 已保存设备，当前未在局域网探测到信标（跨网或离线待唤醒）。
    SavedOffline,
}

/// 将 Microsoft Windows App 风格 Fluent Dark 主题应用到全局 `egui::Context`。
pub(super) fn apply_windows_app_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    let mut style = (*ctx.global_style()).clone();

    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(10.0, 6.0);
    style.spacing.window_margin = Margin::same(14);
    style.spacing.menu_margin = Margin::same(8);
    style.spacing.combo_height = 240.0;
    style.spacing.scroll.bar_width = 7.0;

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_APP;
    visuals.window_fill = BG_ELEVATED;
    visuals.faint_bg_color = Color32::from_rgb(0x1D, 0x20, 0x27);
    visuals.extreme_bg_color = Color32::from_rgb(0x13, 0x15, 0x1A);
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.warn_fg_color = STATUS_WARN;
    visuals.error_fg_color = STATUS_ERR;
    visuals.hyperlink_color = ACCENT_LIGHT;

    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(10);
    visuals.window_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.window_shadow = egui::epaint::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_rgba_unmultiplied(0, 0, 0, 115),
    };
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_rgba_unmultiplied(0, 0, 0, 125),
    };

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0, 120, 212, 90);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_LIGHT);

    let r6 = CornerRadius::same(6);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.weak_bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = r6;

    visuals.widgets.inactive.bg_fill = BG_CONTROL;
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 10);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = r6;

    visuals.widgets.hovered.bg_fill = BG_CONTROL_HOVER;
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 20);
    visuals.widgets.hovered.bg_stroke =
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 50));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = r6;
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = Color32::from_rgb(0x3D, 0x44, 0x52);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgba_unmultiplied(76, 194, 255, 42);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_LIGHT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.corner_radius = r6;
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.bg_fill = BG_CONTROL_HOVER;
    visuals.widgets.open.weak_bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 24);
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, ACCENT_LIGHT);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.open.corner_radius = r6;

    style.visuals = visuals;
    ctx.set_global_style(style);
}

/// Fluent 品牌蓝主按钮（用于「+ 添加设备」、「连接」、「保存并应用」等主要动作）。
pub(super) fn primary_button(ui: &mut Ui, label: &str, enabled: bool) -> egui::Response {
    let btn = egui::Button::new(RichText::new(label).color(Color32::WHITE).strong())
        .fill(if enabled {
            ACCENT_BLUE
        } else {
            Color32::from_rgb(0x2D, 0x3A, 0x48)
        })
        .stroke(Stroke::new(
            1.0,
            if enabled {
                ACCENT_BLUE_HOVER
            } else {
                BORDER_SUBTLE
            },
        ))
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(0.0, 30.0));
    ui.add_enabled(enabled, btn)
}

/// 绘制左侧导航栏单项（38pt 高，选中态绘制 Windows 11 标志性 3px × 18px 亮蓝竖条）。
pub(super) fn draw_nav_item(
    ui: &mut Ui,
    selected: bool,
    icon: &str,
    label: &str,
    badge: Option<(usize, Color32)>,
) -> egui::Response {
    let width = ui.available_width();
    let desired = Vec2::new(width, 38.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();

    let bg = if selected {
        Color32::from_rgba_unmultiplied(255, 255, 255, 22)
    } else if hovered {
        Color32::from_rgba_unmultiplied(255, 255, 255, 11)
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        painter.rect_filled(rect, CornerRadius::same(6), bg);
    }

    if selected {
        let indicator = Rect::from_center_size(
            Pos2::new(rect.left() + 2.5, rect.center().y),
            Vec2::new(3.0, 18.0),
        );
        painter.rect_filled(indicator, CornerRadius::same(2), ACCENT_LIGHT);
    }

    let text_color = if selected || hovered {
        TEXT_PRIMARY
    } else {
        TEXT_SECONDARY
    };
    painter.text(
        Pos2::new(rect.left() + 14.0, rect.center().y),
        Align2::LEFT_CENTER,
        icon,
        FontId::proportional(14.5),
        if selected { ACCENT_LIGHT } else { text_color },
    );
    painter.text(
        Pos2::new(rect.left() + 38.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.5),
        text_color,
    );

    if let Some((count, color)) = badge
        && count > 0
    {
        let text = count.to_string();
        let galley = painter.layout_no_wrap(
            text,
            FontId::proportional(11.0),
            if color == ACCENT_LIGHT {
                Color32::from_rgb(12, 16, 22)
            } else {
                TEXT_PRIMARY
            },
        );
        let pill_w = (galley.size().x + 10.0).max(20.0);
        let pill_rect = Rect::from_center_size(
            Pos2::new(rect.right() - 10.0 - pill_w * 0.5, rect.center().y),
            Vec2::new(pill_w, 18.0),
        );
        painter.rect_filled(pill_rect, CornerRadius::same(9), color);
        painter.galley(
            pill_rect.center() - galley.size() * 0.5,
            galley,
            Color32::WHITE,
        );
    }

    response
}

/// 绘制带状态圆点的紧凑胶囊徽标。
pub(super) fn draw_status_pill(
    ui: &mut Ui,
    dot_color: Color32,
    text: &str,
    text_color: Color32,
    clickable: bool,
) -> egui::Response {
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_owned(), FontId::proportional(11.5), text_color);
    let desired = Vec2::new(galley.size().x + 24.0, 22.0);
    let sense = if clickable {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(desired, sense);
    let bg = if clickable && response.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 24)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 11)
    };
    let stroke_color =
        Color32::from_rgba_unmultiplied(dot_color.r(), dot_color.g(), dot_color.b(), 88);
    ui.painter().rect_filled(rect, CornerRadius::same(11), bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(11),
        Stroke::new(1.0, stroke_color),
        StrokeKind::Inside,
    );
    ui.painter().circle_filled(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        3.2,
        dot_color,
    );
    ui.painter().galley(
        Pos2::new(rect.left() + 17.0, rect.center().y - galley.size().y * 0.5),
        galley,
        text_color,
    );
    response
}

/// 卡片分组容器（Fluent Dark 设置页 / 本机访问页通用）。
pub(super) fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(16))
}

/// 在设备卡片顶部区域绘制 16:10 高 DPI 矢量显示器与壁纸光影预览图。
pub(super) fn draw_pc_thumbnail(
    painter: &egui::Painter,
    rect: Rect,
    state: ThumbnailState,
    platform_hint: &str,
) {
    let radius = CornerRadius {
        nw: 9,
        ne: 9,
        sw: 0,
        se: 0,
    };
    let (top_color, bottom_color, glow_color, screen_accent) = match state {
        ThumbnailState::Connected => (
            Color32::from_rgb(0x10, 0x26, 0x3D),
            Color32::from_rgb(0x18, 0x41, 0x62),
            Color32::from_rgba_unmultiplied(76, 194, 255, 58),
            ACCENT_LIGHT,
        ),
        ThumbnailState::OnlineLan => (
            BG_PREVIEW_TOP,
            BG_PREVIEW_BOTTOM,
            Color32::from_rgba_unmultiplied(56, 168, 232, 38),
            Color32::from_rgb(86, 182, 240),
        ),
        ThumbnailState::SavedOffline => (
            Color32::from_rgb(0x18, 0x1B, 0x22),
            Color32::from_rgb(0x20, 0x25, 0x2F),
            Color32::from_rgba_unmultiplied(120, 136, 160, 18),
            Color32::from_rgb(104, 118, 138),
        ),
    };

    painter.rect_filled(rect, radius, top_color);
    let lower_half = Rect::from_min_max(
        Pos2::new(rect.left(), rect.center().y - rect.height() * 0.1),
        rect.max,
    );
    painter.rect_filled(lower_half, CornerRadius::ZERO, bottom_color);

    // 柔和光晕圆弧，模拟 Windows 11 Bloom 壁纸质感。
    let clipped = painter.with_clip_rect(rect);
    clipped.circle_filled(
        Pos2::new(rect.center().x, rect.center().y + rect.height() * 0.18),
        rect.height() * 0.56,
        glow_color,
    );
    clipped.circle_filled(
        Pos2::new(
            rect.left() + rect.width() * 0.22,
            rect.top() + rect.height() * 0.24,
        ),
        rect.height() * 0.28,
        Color32::from_rgba_unmultiplied(
            screen_accent.r(),
            screen_accent.g(),
            screen_accent.b(),
            14,
        ),
    );

    // 居中矢量显示器轮廓。
    let mon_h = (rect.height() * 0.54).clamp(44.0, 68.0);
    let mon_w = mon_h * 1.68;
    let monitor_rect = Rect::from_center_size(
        Pos2::new(rect.center().x, rect.center().y - 3.0),
        Vec2::new(mon_w, mon_h),
    );
    // 底座与支架。
    let stand_top = Pos2::new(monitor_rect.center().x, monitor_rect.bottom());
    clipped.rect_filled(
        Rect::from_min_max(
            Pos2::new(stand_top.x - 3.5, stand_top.y),
            Pos2::new(stand_top.x + 3.5, stand_top.y + 8.0),
        ),
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(210, 222, 238, 70),
    );
    clipped.rect_filled(
        Rect::from_center_size(
            Pos2::new(stand_top.x, stand_top.y + 8.5),
            Vec2::new(28.0, 3.0),
        ),
        CornerRadius::same(2),
        Color32::from_rgba_unmultiplied(210, 222, 238, 90),
    );
    // 屏幕外框与内屏。
    clipped.rect_filled(
        monitor_rect,
        CornerRadius::same(5),
        Color32::from_rgb(0x10, 0x13, 0x18),
    );
    clipped.rect_stroke(
        monitor_rect,
        CornerRadius::same(5),
        Stroke::new(
            1.4,
            if state == ThumbnailState::Connected {
                ACCENT_LIGHT
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 58)
            },
        ),
        StrokeKind::Inside,
    );
    let inner = monitor_rect.shrink(3.0);
    clipped.rect_filled(
        inner,
        CornerRadius::same(2),
        if state == ThumbnailState::SavedOffline {
            Color32::from_rgb(0x1B, 0x20, 0x2A)
        } else {
            Color32::from_rgb(0x0D, 0x35, 0x5C)
        },
    );
    // 屏幕内部抽象桌面花瓣与任务栏。
    clipped.circle_filled(
        Pos2::new(inner.center().x, inner.center().y - 1.0),
        inner.height() * 0.34,
        Color32::from_rgba_unmultiplied(
            screen_accent.r(),
            screen_accent.g(),
            screen_accent.b(),
            120,
        ),
    );
    clipped.circle_filled(
        Pos2::new(inner.center().x + 5.0, inner.center().y + 2.0),
        inner.height() * 0.24,
        Color32::from_rgba_unmultiplied(180, 230, 255, 72),
    );
    let taskbar = Rect::from_min_max(Pos2::new(inner.left(), inner.bottom() - 4.0), inner.max);
    clipped.rect_filled(
        taskbar,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(10, 14, 22, 165),
    );

    if !platform_hint.trim().is_empty() {
        clipped.text(
            Pos2::new(rect.left() + 10.0, rect.bottom() - 9.0),
            Align2::LEFT_BOTTOM,
            platform_hint,
            FontId::proportional(10.5),
            Color32::from_rgba_unmultiplied(220, 230, 245, 160),
        );
    }

    // 底部极细分隔线。
    painter.line_segment(
        [
            Pos2::new(rect.left(), rect.bottom()),
            Pos2::new(rect.right(), rect.bottom()),
        ],
        Stroke::new(1.0, BORDER_SUBTLE),
    );
}
