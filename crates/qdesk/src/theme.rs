//! 主题：暖纸实验笔记本（暖纸底 × 深绿主色 × 宋体标题 × 等宽数字）。
//!
//! 设计令牌分四层：
//!   1. 色板：暖纸基底（BG → PANEL → CARD → CARD_HI）+ 发丝描边 + 深绿强调 + 涨红跌绿；
//!   2. 字体：中文可读优先（微软雅黑 / 等线 / 黑体兜底），标题走宋体衬线族，数字一律走等宽（Consolas → Hack）；
//!   3. 圆角与描边：纸面卡片 8px / 控件 6px / 胶囊 12px，1px 发丝线；
//!   4. 控件：自绘按钮 / 页签 / 胶囊，带 hover / pressed 反馈，深绿只留给「当前选中」与「主行动」。

use std::sync::Arc;

use eframe::egui;
use egui::{
    Color32, CornerRadius, FontFamily, FontId, Frame, Margin, Pos2, RichText, Sense, Stroke,
    TextStyle, Vec2,
};

// ---------- 色板：暖纸基底 ----------

/// 画布：暖纸底色。
pub const BG: Color32 = Color32::from_rgb(0xF7, 0xF5, 0xF0);
/// 左侧导航 / 面板。
pub const PANEL: Color32 = Color32::from_rgb(0xF2, 0xEF, 0xE7);
/// 卡片表面（纸白）。
pub const CARD: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);
/// 选中 / 悬浮表面。
pub const CARD_HI: Color32 = Color32::from_rgb(0xFB, 0xF9, 0xF4);
/// 发丝描边。
pub const BORDER: Color32 = Color32::from_rgb(0xE4, 0xE0, 0xD6);
/// 强调描边 / 展开卡片 / 虚线提示。
pub const BORDER_HI: Color32 = Color32::from_rgb(0xCF, 0xC7, 0xB4);
/// 图表网格线（几乎隐入纸面）。
pub const GRID: Color32 = Color32::from_rgb(0xEF, 0xEB, 0xE1);
/// 卡片内部分隔线。
pub const LINE2: Color32 = Color32::from_rgb(0xF0, 0xEC, 0xE3);

// ---------- 色板：文字层级 ----------

/// 主文字：墨色。
pub const TEXT: Color32 = Color32::from_rgb(0x1A, 0x1A, 0x18);
/// 次级文字：标签、说明。
pub const MUTED: Color32 = Color32::from_rgb(0x6B, 0x6A, 0x63);
/// 三级文字：注释、时间戳、单位。
pub const FAINT: Color32 = Color32::from_rgb(0x8C, 0x8A, 0x80);

// ---------- 色板：语义色 ----------

/// 深绿主色：当前选中、主行动、策略净值。
pub const ACCENT: Color32 = Color32::from_rgb(0x1F, 0x4E, 0x3D);
/// 深绿高亮：hover。
pub const ACCENT_HI: Color32 = Color32::from_rgb(0x2E, 0x6B, 0x55);
/// 浅绿底：选中态填充。
pub const ACCENT_DIM: Color32 = Color32::from_rgb(0xDC, 0xE8, 0xE1);
/// 深绿底上的浅纸文字。
pub const INK: Color32 = Color32::from_rgb(0xF7, 0xF5, 0xF0);
/// 涨：红（A 股习惯）。
pub const UP: Color32 = Color32::from_rgb(0xC8, 0x41, 0x2B);
/// 跌：绿。
pub const DOWN: Color32 = Color32::from_rgb(0x1F, 0x7A, 0x4D);
/// 策略净值曲线：深绿实线。
pub const CURVE: Color32 = Color32::from_rgb(0x1F, 0x4E, 0x3D);
/// 基准（沪深300）：灰虚线。
pub const BENCH: Color32 = Color32::from_rgb(0x8C, 0x8A, 0x80);
/// MA20 均线：暖赭石（纸面上与深绿 MA5 区分，又不过分抢眼）。
pub const MA20: Color32 = Color32::from_rgb(0xB0, 0x8A, 0x4F);
/// 图表悬浮十字线。
pub const CROSSHAIR: Color32 = Color32::from_rgb(0xB9, 0xB3, 0xA4);
/// 图表悬浮提示框底色。
pub const TOOLTIP_BG: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);
/// 底栏：深墨底。
pub const STATUS_BG: Color32 = Color32::from_rgb(0x1A, 0x1A, 0x18);
/// 底栏主文字。
pub const STATUS_FG: Color32 = Color32::from_rgb(0xE8, 0xE4, 0xDA);
/// 底栏次级文字。
pub const STATUS_DIM: Color32 = Color32::from_rgb(0x9C, 0x97, 0x8C);
/// 底栏状态点：就绪。
pub const STATUS_OK: Color32 = Color32::from_rgb(0x7F, 0xC9, 0xA9);
/// 底栏状态点：运行中。
pub const STATUS_BUSY: Color32 = Color32::from_rgb(0xE8, 0xC1, 0x5A);
/// 底栏状态点：出错。
pub const STATUS_ERR: Color32 = Color32::from_rgb(0xE5, 0x8B, 0x79);
// ---------- 字号层级（px） ----------

/// 大标题 / 封面数字。
pub const FS_DISPLAY: f32 = 28.0;
/// KPI 主数值。
pub const FS_KPI: f32 = 22.0;
/// 品牌标题。
pub const FS_H1: f32 = 17.0;
/// 小节标题。
pub const FS_H2: f32 = 13.5;
/// 正文。
pub const FS_BODY: f32 = 12.5;
/// 字段标签 / 次级说明。
pub const FS_SMALL: f32 = 11.5;
/// 微标签 / 胶囊 / 坐标刻度。
pub const FS_MICRO: f32 = 10.5;

// ---------- 圆角层级（px）：纸面 ----------

/// 卡片。
pub const R_CARD: u8 = 8;
/// 控件（按钮 / 页签 / 输入框）。
pub const R_CTRL: u8 = 6;
/// 标签 / 胶囊。
pub const R_TAG: u8 = 12;

/// 给语义色叠透明度，用于选中底、胶囊底、面积填充。
#[inline]
pub fn tint(c: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha)
}

pub fn sign_color(v: f64) -> Color32 {
    if !v.is_finite() || v == 0.0 {
        TEXT
    } else if v > 0.0 {
        UP
    } else {
        DOWN
    }
}

// ---------- 容器 ----------

pub fn card() -> Frame {
    Frame::new()
        .fill(CARD)
        .corner_radius(R_CARD)
        .inner_margin(Margin::same(14))
        .stroke(Stroke::new(1.0, BORDER))
}

pub fn soft_card() -> Frame {
    Frame::new()
        .fill(CARD)
        .corner_radius(R_CTRL)
        .inner_margin(Margin::symmetric(12, 10))
        .stroke(Stroke::new(1.0, BORDER))
}

/// 页面内横向参数条容器：纸白底 + 发丝描边 + 收紧内边距。
pub fn strip_frame() -> Frame {
    Frame::new()
        .fill(CARD)
        .corner_radius(R_CARD)
        .inner_margin(Margin::symmetric(14, 10))
        .stroke(Stroke::new(1.0, BORDER))
}

/// 横向发丝分隔线（占满当前可用宽度）。
pub fn hairline(ui: &mut egui::Ui) {
    let w = ui.available_width().max(1.0);
    let (r, p) = ui.allocate_painter(Vec2::new(w, 1.0), Sense::hover());
    p.hline(r.rect.x_range(), r.rect.center().y, Stroke::new(1.0, BORDER));
}

/// 卡片内部分隔线（更浅一档）。
pub fn hairline_soft(ui: &mut egui::Ui) {
    let w = ui.available_width().max(1.0);
    let (r, p) = ui.allocate_painter(Vec2::new(w, 1.0), Sense::hover());
    p.hline(r.rect.x_range(), r.rect.center().y, Stroke::new(1.0, LINE2));
}

/// 竖向发丝分隔线（固定高度，用于参数条内分组）。
pub fn vline(ui: &mut egui::Ui, height: f32) {
    let (r, p) = ui.allocate_painter(Vec2::new(1.0, height), Sense::hover());
    p.vline(r.rect.center().x, r.rect.y_range(), Stroke::new(1.0, BORDER));
}

/// 小节标题：左侧一条深绿竖条 + 文字（保持紧凑，可放在带右对齐按钮的横排里）。
pub fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 7.0;
        let (r, p) = ui.allocate_painter(Vec2::new(3.0, 13.0), Sense::hover());
        let rect = egui::Rect::from_min_size(r.rect.left_top(), Vec2::new(3.0, 13.0));
        p.rect_filled(rect, CornerRadius::same(1), ACCENT);
        ui.label(RichText::new(text).size(FS_H2).strong().color(TEXT));
    });
}

pub fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(FS_SMALL).color(MUTED));
}

// ---------- 自绘控件 ----------

fn paint_label(
    painter: &egui::Painter,
    rect: egui::Rect,
    text: &str,
    font: FontId,
    color: Color32,
) {
    let g = painter.layout_no_wrap(text.to_owned(), font, color);
    let pos = Pos2::new(
        rect.center().x - g.size().x * 0.5,
        rect.center().y - g.size().y * 0.5,
    );
    painter.galley(pos, g, color);
}

/// 顶部导航页签（保留兼容：新布局的导航在左侧，不再使用顶部页签）。
#[allow(dead_code)]
pub fn tab_button(ui: &mut egui::Ui, text: &str, active: bool) -> bool {
    let font = FontId::proportional(13.5);
    let measure = ui.painter().layout_no_wrap(text.to_owned(), font.clone(), MUTED);
    let size = Vec2::new(measure.size().x + 22.0, 32.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = resp.hovered();
    let color = if active {
        ACCENT
    } else if hovered {
        TEXT
    } else {
        MUTED
    };
    let painter = ui.painter();
    if hovered && !active {
        painter.rect_filled(
            rect.shrink2(Vec2::new(1.0, 3.0)),
            CornerRadius::same(R_CTRL),
            CARD_HI,
        );
    }
    let y = rect.bottom() - 1.0;
    if active {
        painter.line_segment(
            [
                Pos2::new(rect.left() + 6.0, y),
                Pos2::new(rect.right() - 6.0, y),
            ],
            Stroke::new(2.0, ACCENT),
        );
    }
    paint_label(painter, rect, text, font, color);
    resp.clicked()
}

/// 报表 / 面板内的小页签（胶囊形）：激活 = 浅绿底 + 深绿字；未激活 = 透明底 + 弱字。
pub fn sub_tab(ui: &mut egui::Ui, text: &str, active: bool) -> bool {
    let font = FontId::proportional(12.0);
    let measure = ui.painter().layout_no_wrap(text.to_owned(), font.clone(), TEXT);
    let size = Vec2::new(measure.size().x + 22.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = resp.hovered();
    let (fill, color) = if active {
        (ACCENT_DIM, ACCENT)
    } else if hovered {
        (CARD_HI, TEXT)
    } else {
        (Color32::TRANSPARENT, MUTED)
    };
    let painter = ui.painter();
    if fill != Color32::TRANSPARENT {
        painter.rect_filled(rect, CornerRadius::same(13), fill);
    }
    paint_label(painter, rect, text, font, color);
    resp.clicked()
}

/// 主行动按钮（定宽版）：顶栏 / 横向参数条内的「开始回测 / 开始扫描」。
pub fn primary_button_sized(
    ui: &mut egui::Ui,
    text: &str,
    enabled: bool,
    width: f32,
    height: f32,
) -> bool {
    let enabled = enabled && ui.is_enabled();
    let size = Vec2::new(width, height);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let resp = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    let (fill, stroke, color) = if !enabled {
        (CARD_HI, BORDER, FAINT)
    } else if resp.is_pointer_button_down_on() {
        (ACCENT_HI, ACCENT_HI, INK)
    } else if resp.hovered() {
        (ACCENT_HI, ACCENT_HI, INK)
    } else {
        (ACCENT, ACCENT, INK)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(R_CTRL), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(R_CTRL),
        Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    paint_label(painter, rect, text, FontId::proportional(12.5), color);
    enabled && resp.clicked()
}

/// 快捷区间 / 筛选小按钮（胶囊形）：激活 = 深绿实底 + 浅纸字。
pub fn chip_button(ui: &mut egui::Ui, text: &str, active: bool) -> bool {
    let enabled = ui.is_enabled();
    let font = FontId::proportional(11.5);
    let measure = ui.painter().layout_no_wrap(text.to_owned(), font.clone(), TEXT);
    let size = Vec2::new(measure.size().x + 22.0, 26.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let resp = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    let (fill, stroke, color) = if !enabled {
        (CARD, BORDER, FAINT)
    } else if active {
        (ACCENT, ACCENT, INK)
    } else if resp.is_pointer_button_down_on() {
        (ACCENT_DIM, BORDER_HI, TEXT)
    } else if resp.hovered() {
        (CARD_HI, BORDER_HI, TEXT)
    } else {
        (CARD, BORDER, MUTED)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(13), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(13),
        Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    paint_label(painter, rect, text, font, color);
    enabled && resp.clicked()
}

/// 次级按钮：发丝描边 + 纸白底，hover 提亮描边与文字。
pub fn ghost_button(ui: &mut egui::Ui, text: &str) -> bool {
    let enabled = ui.is_enabled();
    let font = FontId::proportional(12.0);
    let measure = ui.painter().layout_no_wrap(text.to_owned(), font.clone(), TEXT);
    let size = Vec2::new((measure.size().x + 20.0).max(40.0), 26.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let resp = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    let (fill, stroke, color) = if !enabled {
        (CARD, BORDER, FAINT)
    } else if resp.is_pointer_button_down_on() {
        (ACCENT_DIM, BORDER_HI, TEXT)
    } else if resp.hovered() {
        (CARD_HI, BORDER_HI, TEXT)
    } else {
        (CARD, BORDER, TEXT)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(R_CTRL), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(R_CTRL),
        Stroke::new(1.0, stroke),
        egui::StrokeKind::Inside,
    );
    paint_label(painter, rect, text, font, color);
    enabled && resp.clicked()
}

/// KPI 卡片：小号弱标签 + 等宽大数值 + 弱说明。数值单行不换行。
pub fn kpi_card(ui: &mut egui::Ui, label: &str, value: &str, color: Color32, sub: &str) {
    kpi_card_h(ui, label, value, color, sub, 66.0);
}

/// 同 [`kpi_card`]，可指定最小高度（多张卡并排时对齐用）。
pub fn kpi_card_h(
    ui: &mut egui::Ui,
    label: &str,
    value: &str,
    color: Color32,
    sub: &str,
    min_h: f32,
) {
    Frame::new()
        .fill(CARD)
        .corner_radius(R_CARD)
        .inner_margin(Margin::symmetric(14, 11))
        .stroke(Stroke::new(1.0, BORDER))
        .show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.set_min_width(ui.available_width());
            ui.set_min_height(min_h);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(RichText::new(label).size(FS_SMALL).color(MUTED));
                ui.label(mono(value, FS_KPI, color).strong());
                if !sub.is_empty() {
                    ui.label(RichText::new(sub).size(FS_MICRO).color(FAINT));
                }
            });
        });
}

/// 主角 KPI 卡（深绿底浅字）：实验笔记本里唯一被填色的卡片，只给「总收益」。
pub fn kpi_card_lead(
    ui: &mut egui::Ui,
    label: &str,
    value: &str,
    color: Color32,
    subs: &[String],
    min_h: f32,
) {
    Frame::new()
        .fill(ACCENT)
        .corner_radius(R_CARD)
        .inner_margin(Margin::symmetric(14, 11))
        .stroke(Stroke::new(1.0, ACCENT))
        .show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.set_min_width(ui.available_width());
            ui.set_min_height(min_h);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(RichText::new(label).size(FS_SMALL).color(tint(INK, 185)));
                ui.label(mono(value, FS_KPI, color).strong());
                for s in subs {
                    if !s.is_empty() {
                        ui.label(RichText::new(s).size(FS_MICRO).color(tint(INK, 165)));
                    }
                }
            });
        });
}

/// 状态胶囊：语义色圆点 + 等宽文字 + 同色系浅底与描边。
pub fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    let font = FontId::monospace(FS_MICRO);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, color);
    let dot = 5.0;
    let gap = 5.0;
    let pad_x = 8.0;
    let height = 22.0;
    let width = pad_x * 2.0 + dot + gap + galley.size().x;
    let (rect, _resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(R_TAG), tint(color, 22));
    painter.rect_stroke(
        rect,
        CornerRadius::same(R_TAG),
        Stroke::new(1.0, tint(color, 70)),
        egui::StrokeKind::Inside,
    );
    painter.circle_filled(
        Pos2::new(rect.left() + pad_x + dot * 0.5, rect.center().y),
        dot * 0.5,
        color,
    );
    let text_pos = Pos2::new(
        rect.left() + pad_x + dot + gap,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, color);
}

/// 中性胶囊：无圆点，纸白底 + 发丝描边 + 弱文字。
pub fn pill_plain(ui: &mut egui::Ui, text: &str) {
    let font = FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, MUTED);
    let pad_x = 10.0;
    let height = 24.0;
    let width = pad_x * 2.0 + galley.size().x;
    let (rect, _resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(R_TAG), CARD);
    painter.rect_stroke(
        rect,
        CornerRadius::same(R_TAG),
        Stroke::new(1.0, BORDER),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(rect.left() + pad_x, rect.center().y - galley.size().y * 0.5),
        galley,
        MUTED,
    );
}

/// 信息胶囊：前缀弱字 + 等宽加粗数值（顶栏「数据截至 2026-12-25」）。
pub fn pill_info(ui: &mut egui::Ui, prefix: &str, value: &str) {
    let _ = pill_info_resp(ui, prefix, value);
}

/// 同 [`pill_info`]，但返回可挂 hover 提示的 Response（用于解释日期口径）。
pub fn pill_info_resp(ui: &mut egui::Ui, prefix: &str, value: &str) -> egui::Response {
    let g1 = ui
        .painter()
        .layout_no_wrap(prefix.to_owned(), FontId::proportional(11.5), MUTED);
    let g2 = ui
        .painter()
        .layout_no_wrap(value.to_owned(), FontId::monospace(11.5), TEXT);
    let pad_x = 10.0;
    let gap = 5.0;
    let height = 24.0;
    let width = pad_x * 2.0 + g1.size().x + gap + g2.size().x;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(R_TAG), CARD);
    painter.rect_stroke(
        rect,
        CornerRadius::same(R_TAG),
        Stroke::new(1.0, BORDER),
        egui::StrokeKind::Inside,
    );
    let y = rect.center().y;
    let x0 = rect.left() + pad_x;
    painter.galley(Pos2::new(x0, y - g1.size().y * 0.5), g1.clone(), MUTED);
    painter.galley(
        Pos2::new(x0 + g1.size().x + gap, y - g2.size().y * 0.5),
        g2.clone(),
        TEXT,
    );
    resp
}

/// 标签（tag）：纸面小标签，如「已复现」「基准 -9.80%」。
/// `tone` 为 None 时用中性暖灰底；Some(c) 时用同色系浅底 + 同色字。
pub fn tag(ui: &mut egui::Ui, text: &str, tone: Option<Color32>) {
    let (bg, fg) = match tone {
        Some(c) => (tint(c, 22), c),
        None => (Color32::from_rgb(0xF3, 0xEF, 0xE4), MUTED),
    };
    let font = FontId::proportional(11.0);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let pad_x = 7.0;
    let height = 20.0;
    let width = pad_x * 2.0 + galley.size().x;
    let (rect, _resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(3), bg);
    painter.galley(
        Pos2::new(rect.left() + pad_x, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
}

// ---------- 左侧功能导航 ----------

/// 功能导航图标（自绘线性图标，统一 18px 视觉尺寸）。
#[derive(Clone, Copy)]
pub enum NavIcon {
    Backtest,
    Screen,
    Data,
    Library,
    History,
    Forecast,
    Settings,
    Link,
    Realtime,
    Wallet,
    Calendar,
    Factor,
    Daily,
}

fn paint_nav_icon(p: &egui::Painter, icon: NavIcon, c: Pos2, color: Color32) {
    let s = Stroke::new(1.6, color);
    match icon {
        NavIcon::Backtest => {
            // 三根柱：回测净值柱状图
            for (dx, h) in [(-4.6f32, 6.0f32), (0.0, 11.0), (4.6, 8.0)] {
                let r = egui::Rect::from_min_size(
                    Pos2::new(c.x + dx - 1.4, c.y + 5.5 - h),
                    Vec2::new(2.8, h),
                );
                p.rect_filled(r, CornerRadius::same(1), color);
            }
        }
        NavIcon::Screen => {
            // 放大镜：选股扫描
            p.circle_stroke(Pos2::new(c.x - 1.0, c.y - 1.0), 4.6, s);
            p.line_segment(
                [Pos2::new(c.x + 2.4, c.y + 2.4), Pos2::new(c.x + 6.0, c.y + 6.0)],
                s,
            );
        }
        NavIcon::Data => {
            // 数据行：三行 + 行首圆点
            for dy in [-4.5f32, 0.0, 4.5] {
                p.circle_filled(Pos2::new(c.x - 4.5, c.y + dy), 1.1, color);
                p.line_segment(
                    [Pos2::new(c.x - 1.5, c.y + dy), Pos2::new(c.x + 5.5, c.y + dy)],
                    s,
                );
            }
        }
        NavIcon::Library => {
            // 2x2 网格：策略库
            for dx in [-4.8f32, 0.6] {
                for dy in [-4.8f32, 0.6] {
                    p.rect_stroke(
                        egui::Rect::from_min_size(Pos2::new(c.x + dx, c.y + dy), Vec2::new(4.2, 4.2)),
                        CornerRadius::same(1),
                        Stroke::new(1.4, color),
                        egui::StrokeKind::Inside,
                    );
                }
            }
        }
        NavIcon::History => {
            // 时钟：运行记录
            p.circle_stroke(c, 5.4, s);
            p.line_segment([c, Pos2::new(c.x, c.y - 3.2)], s);
            p.line_segment([c, Pos2::new(c.x + 2.6, c.y + 1.2)], s);
        }
        NavIcon::Forecast => {
            // 折线 + 节点：预测 → 验证 → 改进
            let pts = [
                Pos2::new(c.x - 5.6, c.y + 2.6),
                Pos2::new(c.x - 1.8, c.y - 1.2),
                Pos2::new(c.x + 1.2, c.y + 0.8),
                Pos2::new(c.x + 5.4, c.y - 4.2),
            ];
            for w in pts.windows(2) {
                p.line_segment([w[0], w[1]], s);
            }
            for pt in pts {
                p.circle_filled(pt, 1.5, color);
            }
        }
        NavIcon::Settings => {
            // 三根滑杆：设置
            for (dy, kx) in [(-4.5f32, -1.5f32), (0.0, 2.5), (4.5, -3.5)] {
                p.line_segment(
                    [Pos2::new(c.x - 6.0, c.y + dy), Pos2::new(c.x + 6.0, c.y + dy)],
                    Stroke::new(1.4, color),
                );
                p.circle_filled(Pos2::new(c.x + kx, c.y + dy), 1.9, color);
            }
        }
        NavIcon::Link => {
            // 链环：同花顺连接（两个环 + 中间连接线）
            p.circle_stroke(Pos2::new(c.x - 3.6, c.y), 2.8, s);
            p.circle_stroke(Pos2::new(c.x + 3.6, c.y), 2.8, s);
            p.line_segment(
                [Pos2::new(c.x - 0.8, c.y), Pos2::new(c.x + 0.8, c.y)],
                Stroke::new(1.6, color),
            );
        }
        NavIcon::Realtime => {
            // 脉冲折线：实时行情
            let pts = [
                Pos2::new(c.x - 6.0, c.y + 1.5),
                Pos2::new(c.x - 3.0, c.y + 1.5),
                Pos2::new(c.x - 1.2, c.y - 4.5),
                Pos2::new(c.x + 1.4, c.y + 4.5),
                Pos2::new(c.x + 3.2, c.y + 1.5),
                Pos2::new(c.x + 6.0, c.y + 1.5),
            ];
            p.add(egui::Shape::line(pts.to_vec(), s));
        }
        NavIcon::Wallet => {
            // 钱包：虚拟资金池（圆角矩形 + 右侧搭扣）
            p.rect_stroke(
                egui::Rect::from_min_size(Pos2::new(c.x - 6.2, c.y - 4.6), Vec2::new(12.4, 9.2)),
                CornerRadius::same(2),
                Stroke::new(1.5, color),
                egui::StrokeKind::Inside,
            );
            p.rect_filled(
                egui::Rect::from_min_size(Pos2::new(c.x + 1.6, c.y - 1.6), Vec2::new(4.6, 3.2)),
                CornerRadius::same(1),
                color,
            );
            p.circle_filled(Pos2::new(c.x + 3.6, c.y), 0.9, color);
        }
        NavIcon::Calendar => {
            // 日历：圆角方框 + 顶部两个挂环 + 网格点
            p.rect_stroke(
                egui::Rect::from_min_size(Pos2::new(c.x - 6.0, c.y - 4.8), Vec2::new(12.0, 10.6)),
                CornerRadius::same(2),
                Stroke::new(1.5, color),
                egui::StrokeKind::Inside,
            );
            p.line_segment(
                [Pos2::new(c.x - 6.0, c.y - 1.6), Pos2::new(c.x + 6.0, c.y - 1.6)],
                Stroke::new(1.3, color),
            );
            for dx in [-3.4f32, 0.0, 3.4] {
                p.line_segment(
                    [
                        Pos2::new(c.x + dx, c.y - 5.4),
                        Pos2::new(c.x + dx, c.y - 3.6),
                    ],
                    Stroke::new(1.5, color),
                );
                for dy in [1.2f32, 3.6] {
                    p.circle_filled(Pos2::new(c.x + dx, c.y + dy), 0.9, color);
                }
            }
        }
        NavIcon::Factor => {
            // 散点 + 趋势线：多因子 / 可转债
            let pts = [
                Pos2::new(c.x - 4.6, c.y + 3.4),
                Pos2::new(c.x - 2.2, c.y + 0.4),
                Pos2::new(c.x + 0.6, c.y + 1.6),
                Pos2::new(c.x + 4.6, c.y - 3.8),
            ];
            for w in pts.windows(2) {
                p.line_segment([w[0], w[1]], s);
            }
            p.circle_filled(Pos2::new(c.x - 4.6, c.y + 3.4), 1.6, color);
            p.circle_filled(Pos2::new(c.x + 4.6, c.y - 3.8), 1.6, color);
            p.circle_stroke(Pos2::new(c.x + 0.6, c.y + 1.6), 1.9, Stroke::new(1.2, color));
        }
        NavIcon::Daily => {
            // 日报：文档轮廓 + 折角 + 两行文字
            let r = egui::Rect::from_min_size(Pos2::new(c.x - 4.8, c.y - 6.4), Vec2::new(9.6, 12.8));
            p.rect_stroke(
                r,
                CornerRadius::same(1),
                Stroke::new(1.5, color),
                egui::StrokeKind::Inside,
            );
            p.line_segment(
                [
                    Pos2::new(c.x + 1.2, c.y - 6.4),
                    Pos2::new(c.x + 4.8, c.y - 2.8),
                ],
                Stroke::new(1.3, color),
            );
            p.line_segment(
                [
                    Pos2::new(c.x + 4.8, c.y - 2.8),
                    Pos2::new(c.x + 1.2, c.y - 2.8),
                ],
                Stroke::new(1.3, color),
            );
            for dy in [0.4f32, 2.8] {
                p.line_segment(
                    [
                        Pos2::new(c.x - 2.6, c.y + dy),
                        Pos2::new(c.x + 2.8, c.y + dy),
                    ],
                    Stroke::new(1.2, color),
                );
            }
        }
    }
}

/// 左侧功能导航项：图标 + 标签 + 可选右侧徽标。
/// 激活：纸白底 + 左侧 3px 深绿竖条 + 墨色文字；hover：纸白底。
pub fn nav_item(
    ui: &mut egui::Ui,
    icon: NavIcon,
    label: &str,
    active: bool,
    badge: Option<&str>,
) -> bool {
    let w = ui.available_width().max(1.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = resp.hovered();
    let painter = ui.painter();
    if active {
        painter.rect_filled(rect, CornerRadius::same(0), ACCENT_DIM);
        let bar = egui::Rect::from_min_size(
            Pos2::new(rect.left(), rect.top()),
            Vec2::new(3.0, rect.height()),
        );
        painter.rect_filled(bar, CornerRadius::same(0), ACCENT);
    } else if hovered {
        painter.rect_filled(rect, CornerRadius::same(0), CARD_HI);
    }
    let fg = if active {
        ACCENT
    } else if hovered {
        TEXT
    } else {
        MUTED
    };
    let icon_color = if active { ACCENT } else { fg };
    paint_nav_icon(
        painter,
        icon,
        Pos2::new(rect.left() + 16.0 + 8.0, rect.center().y),
        icon_color,
    );
    let g = painter.layout_no_wrap(label.to_owned(), FontId::proportional(13.0), fg);
    let tx = rect.left() + 44.0;
    let ty = rect.center().y - g.size().y * 0.5;
    painter.galley(Pos2::new(tx, ty), g.clone(), fg);
    if active {
        // 模拟加粗：同色再叠一层 0.35px 偏移
        painter.galley(Pos2::new(tx + 0.35, ty), g, fg);
    }
    if let Some(b) = badge {
        let bg = painter.layout_no_wrap(b.to_owned(), FontId::monospace(FS_MICRO), FAINT);
        painter.galley(
            Pos2::new(
                rect.right() - 16.0 - bg.size().x,
                rect.center().y - bg.size().y * 0.5,
            ),
            bg,
            FAINT,
        );
    }
    resp.clicked()
}

// ---------- 数值格式化 ----------

pub fn fmt_money(v: f64) -> String {
    if !v.is_finite() {
        return "-".into();
    }
    let a = v.abs();
    if a >= 1e8 {
        format!("{:.2}亿", v / 1e8)
    } else if a >= 1e4 {
        format!("{:.1}万", v / 1e4)
    } else {
        format!("{:.0}", v)
    }
}

pub fn fmt_yuan(v: f64) -> String {
    if !v.is_finite() {
        return "-".into();
    }
    let neg = v < 0.0;
    let s = format!("{:.2}", v.abs());
    let (int_part, frac) = s.split_once('.').unwrap_or((&s, "00"));
    let mut grouped = String::new();
    for (i, ch) in int_part.chars().enumerate() {
        if i > 0 && (int_part.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{}{}.{}", if neg { "-" } else { "" }, grouped, frac)
}

pub fn fmt_pct(v: f64) -> String {
    if v.is_finite() {
        format!("{:+.2}%", v * 100.0)
    } else {
        "-".into()
    }
}

pub fn fmt_pct_plain(v: f64) -> String {
    if v.is_finite() {
        format!("{:.2}%", v * 100.0)
    } else {
        "-".into()
    }
}

pub fn fmt_num(v: f64, dec: usize) -> String {
    if v.is_finite() {
        format!("{:.*}", dec, v)
    } else {
        "-".into()
    }
}

pub fn clock() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 本机为东八区
    let local = secs + 8 * 3600;
    let h = (local / 3600) % 24;
    let m = (local / 60) % 60;
    let s = local % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

pub fn stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let local = secs + 8 * 3600;
    let h = (local / 3600) % 24;
    let m = (local / 60) % 60;
    let s = local % 60;
    format!("{:02}{:02}{:02}", h, m, s)
}

// ---------- 全局样式 ----------

pub fn setup_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    // 中文正文：微软雅黑优先，等线 / 黑体 / 宋体兜底；放到 Proportional 首位保证中文可读。
    let mut cjk_loaded = false;
    for path in [
        "C:/Windows/Fonts/msyh.ttc",
        "/mnt/c/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/Deng.ttf",
        "/mnt/c/Windows/Fonts/Deng.ttf",
        "C:/Windows/Fonts/simhei.ttf",
        "/mnt/c/Windows/Fonts/simhei.ttf",
        "C:/Windows/Fonts/simsun.ttc",
        "/mnt/c/Windows/Fonts/simsun.ttc",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            let fd = egui::FontData::from_owned(bytes);
            fonts.font_data.insert("cjk".to_owned(), Arc::new(fd));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_owned());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("cjk".to_owned());
            cjk_loaded = true;
            break;
        }
    }

    // 标题衬线族：宋体（SimSun）优先，缺失时回落到正文中文字体。
    let mut serif_chain: Vec<String> = Vec::new();
    if let Some(bytes) = ["C:/Windows/Fonts/simsun.ttc", "/mnt/c/Windows/Fonts/simsun.ttc"]
        .iter()
        .find_map(|p| std::fs::read(p).ok())
    {
        let fd = egui::FontData::from_owned(bytes);
        fonts.font_data.insert("serif_cjk".to_owned(), Arc::new(fd));
        serif_chain.push("serif_cjk".to_owned());
    }
    if cjk_loaded {
        serif_chain.push("cjk".to_owned());
    }
    if !serif_chain.is_empty() {
        fonts
            .families
            .insert(FontFamily::Name("serif".into()), serif_chain);
    }

    // 等宽数字：Consolas 优先（表格数字对齐），缺失时回落到 egui 内置 Hack。
    if let Some(bytes) = ["C:/Windows/Fonts/consola.ttf", "/mnt/c/Windows/Fonts/consola.ttf"]
        .iter()
        .find_map(|p| std::fs::read(p).ok())
    {
        let fd = egui::FontData::from_owned(bytes);
        fonts.font_data.insert("mono_num".to_owned(), Arc::new(fd));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "mono_num".to_owned());
    }

    ctx.set_fonts(fonts);

    // 暖纸笔记本：浅色基调，纸白输入框，深绿选中态。
    let mut v = egui::Visuals::light();
    v.dark_mode = false;
    v.override_text_color = Some(TEXT);
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.window_stroke = Stroke::new(1.0, BORDER_HI);
    v.window_corner_radius = CornerRadius::same(R_CARD);
    v.menu_corner_radius = CornerRadius::same(R_CTRL);
    v.extreme_bg_color = CARD;
    v.text_edit_bg_color = Some(CARD);
    v.faint_bg_color = CARD_HI;
    v.hyperlink_color = ACCENT;
    v.warn_fg_color = Color32::from_rgb(0xB8, 0x6E, 0x0B);
    v.error_fg_color = UP;
    v.selection.bg_fill = tint(ACCENT, 44);
    v.selection.stroke = Stroke::new(1.0, ACCENT);

    v.widgets.noninteractive.bg_fill = CARD;
    v.widgets.noninteractive.weak_bg_fill = CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(R_CTRL);

    v.widgets.inactive.bg_fill = CARD;
    v.widgets.inactive.weak_bg_fill = CARD;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.inactive.corner_radius = CornerRadius::same(R_CTRL);

    v.widgets.hovered.bg_fill = CARD_HI;
    v.widgets.hovered.weak_bg_fill = CARD_HI;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HI);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.hovered.corner_radius = CornerRadius::same(R_CTRL);

    v.widgets.active.bg_fill = ACCENT_DIM;
    v.widgets.active.weak_bg_fill = ACCENT_DIM;
    v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.active.corner_radius = CornerRadius::same(R_CTRL);

    v.widgets.open = v.widgets.hovered.clone();
    ctx.set_visuals(v);

    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (
                TextStyle::Heading,
                FontId::new(FS_H1 + 1.0, FontFamily::Name("serif".into())),
            ),
            (TextStyle::Body, FontId::new(FS_BODY + 0.5, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(12.5, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(FS_MICRO + 0.5, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(FS_BODY, FontFamily::Monospace)),
        ]
        .into();
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.button_padding = Vec2::new(10.0, 5.0);
        style.spacing.interact_size = Vec2::new(40.0, 26.0);
        style.spacing.window_margin = Margin::same(12);
        style.spacing.menu_margin = Margin::same(6);
        style.spacing.indent = 16.0;
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.floating = true;
        style.animation_time = 0.12;
    });
}

pub fn mono(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text.into())
        .font(FontId::monospace(size))
        .color(color)
}

/// 衬线标题文字（宋体族）。
pub fn serif(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text.into())
        .font(FontId::new(size, FontFamily::Name("serif".into())))
        .color(color)
}
