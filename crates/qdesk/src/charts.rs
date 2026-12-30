//! 自绘图表：净值对比、回撤、每日盈亏、买卖金额、个股 K 线。

use eframe::egui;
use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Shape, Stroke, Ui, Vec2};
use qcore::{format_date, Date};

use crate::analysis::SymbolChart;
use crate::theme::*;

fn date_label(d: Date) -> String {
    let s = format_date(d);
    if s.len() >= 7 {
        s[0..7].to_string()
    } else {
        s
    }
}

fn date_full(d: Date) -> String {
    format_date(d)
}

fn tooltip(painter: &egui::Painter, bounds: Rect, anchor: Pos2, lines: &[(String, Color32)]) {
    let font = FontId::monospace(11.5);
    let mut galleys = Vec::new();
    let mut w = 0.0f32;
    let mut h = 0.0f32;
    for (t, c) in lines {
        let g = painter.layout_no_wrap(t.clone(), font.clone(), *c);
        w = w.max(g.size().x);
        h += g.size().y + 3.0;
        galleys.push(g);
    }
    let size = Vec2::new(w + 18.0, h + 10.0);
    let mut bx = anchor.x + 14.0;
    if bx + size.x > bounds.right() - 2.0 {
        bx = anchor.x - 14.0 - size.x;
    }
    let by = (anchor.y - size.y * 0.5)
        .clamp(bounds.top() + 2.0, (bounds.bottom() - size.y - 2.0).max(bounds.top() + 2.0));
    let r = Rect::from_min_size(Pos2::new(bx, by), size);
    painter.rect_filled(r, CornerRadius::same(R_CARD), TOOLTIP_BG);
    painter.rect_stroke(
        r,
        CornerRadius::same(R_CARD),
        Stroke::new(1.0, BORDER_HI),
        egui::StrokeKind::Inside,
    );
    let mut y = by + 5.0;
    for g in galleys {
        let gh = g.size().y;
        painter.galley(Pos2::new(bx + 9.0, y), g, TEXT);
        y += gh + 3.0;
    }
}

fn y_grid(
    painter: &egui::Painter,
    plot: Rect,
    lo: f64,
    hi: f64,
    ticks: usize,
    fmt: &dyn Fn(f64) -> String,
) {
    let span = (hi - lo).max(1e-12);
    for k in 0..=ticks {
        let v = lo + span * (k as f64 / ticks as f64);
        let y = plot.bottom() - plot.height() * ((v - lo) / span) as f32;
        painter.line_segment(
            [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
            Stroke::new(1.0, GRID),
        );
        painter.text(
            Pos2::new(plot.left() - 8.0, y),
            Align2::RIGHT_CENTER,
            fmt(v),
            FontId::monospace(10.5),
            MUTED,
        );
    }
}

fn x_dates(painter: &egui::Painter, plot: Rect, dates: &[Date], ticks: usize) {
    let n = dates.len();
    if n == 0 {
        return;
    }
    // 按可用宽度收敛刻度数：一个「YYYY-MM」标签约 44px，间距不足 78px 就会互相压字。
    let ticks = ticks.min(((plot.width() / 78.0).floor() as usize).max(1));
    let denom = (n.max(2) - 1) as f32;
    for k in 0..=ticks {
        let idx = (((k as f64 / ticks as f64) * (n - 1) as f64).round() as usize).min(n - 1);
        let x = plot.left() + plot.width() * idx as f32 / denom;
        let align = if k == 0 {
            Align2::LEFT_TOP
        } else if k == ticks {
            Align2::RIGHT_TOP
        } else {
            Align2::CENTER_TOP
        };
        painter.text(
            Pos2::new(x, plot.bottom() + 6.0),
            align,
            date_label(dates[idx]),
            FontId::monospace(10.5),
            MUTED,
        );
    }
}

fn fill_columns(
    painter: &egui::Painter,
    plot: Rect,
    n: usize,
    base_y: f32,
    color: Color32,
    y_of: &dyn Fn(usize) -> Option<f32>,
) {
    if n == 0 {
        return;
    }
    let steps = ((plot.width() / 2.0).max(2.0)) as usize;
    for s in 0..steps {
        let x = plot.left() + plot.width() * s as f32 / (steps - 1) as f32;
        let idx = (((s as f64 / (steps - 1) as f64) * (n - 1) as f64).round() as usize)
            .min(n.saturating_sub(1));
        if let Some(y) = y_of(idx) {
            painter.line_segment(
                [Pos2::new(x, base_y), Pos2::new(x, y)],
                Stroke::new(2.0, color),
            );
        }
    }
}

/// 把长序列按像素列做 min/max 抽稀：每列保留极值点，形状与全量折线一致但顶点数从几千降到约 2×列数。
/// 滚动时每帧只需重新镶嵌这一小批点，是净值/回撤图不掉帧的关键。
fn decimate_series(plot: Rect, values: &[f64], y_of: &dyn Fn(f64) -> f32) -> Vec<Pos2> {
    let n = values.len();
    if n < 2 {
        return Vec::new();
    }
    let cols = (plot.width().ceil() as usize).max(2);
    let x_at = |i: usize| plot.left() + plot.width() * i as f32 / (n - 1) as f32;
    if n <= cols * 2 {
        return (0..n)
            .filter(|&i| values[i].is_finite())
            .map(|i| Pos2::new(x_at(i), y_of(values[i])))
            .collect();
    }
    let bucket = n as f64 / cols as f64;
    let mut out = Vec::with_capacity(cols * 2);
    for c in 0..cols {
        let start = (c as f64 * bucket).floor() as usize;
        let end = (((c + 1) as f64 * bucket).ceil() as usize).min(n);
        if start >= end {
            continue;
        }
        let mut lo_i: Option<usize> = None;
        let mut hi_i: Option<usize> = None;
        let mut lo_v = f64::INFINITY;
        let mut hi_v = f64::NEG_INFINITY;
        for (i, &v) in values.iter().enumerate().take(end).skip(start) {
            if !v.is_finite() {
                continue;
            }
            if v < lo_v {
                lo_v = v;
                lo_i = Some(i);
            }
            if v > hi_v {
                hi_v = v;
                hi_i = Some(i);
            }
        }
        match (lo_i, hi_i) {
            (Some(a), Some(b)) if a == b => out.push(Pos2::new(x_at(a), y_of(values[a]))),
            (Some(a), Some(b)) if a < b => {
                out.push(Pos2::new(x_at(a), y_of(values[a])));
                out.push(Pos2::new(x_at(b), y_of(values[b])));
            }
            (Some(a), Some(b)) => {
                out.push(Pos2::new(x_at(b), y_of(values[b])));
                out.push(Pos2::new(x_at(a), y_of(values[a])));
            }
            _ => {}
        }
    }
    out
}

/// 用一条三角带网格填充折线到基线的面积（替代逐列 line_segment，避免每帧几百次描边）。
fn fill_area_mesh(painter: &egui::Painter, pts: &[Pos2], base_y: f32, color: Color32) {
    if pts.len() < 2 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    for p in pts {
        mesh.colored_vertex(Pos2::new(p.x, base_y), color);
        mesh.colored_vertex(*p, color);
    }
    for i in 0..pts.len() - 1 {
        let b = (i * 2) as u32;
        mesh.add_triangle(b, b + 1, b + 2);
        mesh.add_triangle(b + 1, b + 3, b + 2);
    }
    painter.add(Shape::mesh(mesh));
}

fn legend_item(painter: &egui::Painter, pos: Pos2, color: Color32, text: &str) {
    painter.line_segment(
        [pos, Pos2::new(pos.x + 14.0, pos.y)],
        Stroke::new(2.5, color),
    );
    painter.text(
        Pos2::new(pos.x + 19.0, pos.y),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(11.0),
        MUTED,
    );
}

fn legend_width(text: &str) -> f32 {
    19.0 + text.chars().count() as f32 * 11.0 + 14.0
}

/// 虚线折线：按 dash/gap 像素步进，跨段连续相位（基准线用）。
fn dashed_line(painter: &egui::Painter, pts: &[Pos2], stroke: Stroke, dash: f32, gap: f32) {
    let cycle = (dash + gap).max(0.5);
    let mut phase = 0.0f32;
    for w in pts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let seg = (b - a).length();
        if seg <= 1e-4 {
            continue;
        }
        let dir = (b - a) / seg;
        let mut t = 0.0f32;
        while t < seg {
            let in_cycle = phase % cycle;
            let remain = if in_cycle < dash {
                dash - in_cycle
            } else {
                cycle - in_cycle
            };
            let step = remain.min(seg - t).max(0.01);
            if in_cycle < dash {
                painter.line_segment([a + dir * t, a + dir * (t + step)], stroke);
            }
            t += step;
            phase += step;
        }
    }
}

fn legend_item_dashed(painter: &egui::Painter, pos: Pos2, color: Color32, text: &str) {
    dashed_line(
        painter,
        &[pos, Pos2::new(pos.x + 14.0, pos.y)],
        Stroke::new(1.5, color),
        3.0,
        2.0,
    );
    painter.text(
        Pos2::new(pos.x + 19.0, pos.y),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(11.0),
        MUTED,
    );
}

// ---------- 净值对比 ----------

pub fn draw_nav(
    ui: &mut Ui,
    dates: &[Date],
    nav: &[f64],
    bench: &[f64],
    height: f32,
) -> Option<usize> {
    let width = ui.available_width().max(240.0);
    let (resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = resp.rect;
    let n = nav.len();
    if n < 2 {
        return None;
    }
    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 56.0, rect.top() + 24.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 22.0),
    );
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for i in 0..n {
        for v in [nav[i], bench[i]] {
            if v.is_finite() {
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
    }
    if !lo.is_finite() || !hi.is_finite() {
        return None;
    }
    if !(hi > lo) {
        hi = lo + 0.01;
    }
    let pad = (hi - lo) * 0.08;
    let (lo, hi) = (lo - pad, hi + pad);
    let span = hi - lo;
    let x_of = |i: usize| plot.left() + plot.width() * i as f32 / (n - 1) as f32;
    let y_of = |v: f64| plot.bottom() - plot.height() * ((v - lo) / span) as f32;

    // 图例
    legend_item(&painter, Pos2::new(rect.left() + 6.0, rect.top() + 10.0), CURVE, "策略净值");
    legend_item_dashed(
        &painter,
        Pos2::new(rect.left() + 6.0 + legend_width("策略净值"), rect.top() + 10.0),
        BENCH,
        "沪深300",
    );

    y_grid(&painter, plot, lo, hi, 4, &|v| format!("{:+.0}%", (v - 1.0) * 100.0));

    // 策略面积 + 基准线 + 策略线：统一先按像素列 min/max 抽稀，滚动时不再每帧镶嵌 8795 个点。
    let nav_pts = decimate_series(plot, nav, &y_of);
    let bench_pts = decimate_series(plot, bench, &y_of);
    fill_area_mesh(&painter, &nav_pts, plot.bottom(), tint(CURVE, 20));
    if bench_pts.len() >= 2 {
        dashed_line(&painter, &bench_pts, Stroke::new(1.4, BENCH), 4.0, 3.0);
    }
    if nav_pts.len() >= 2 {
        painter.add(Shape::line(nav_pts, Stroke::new(2.0, CURVE)));
    }
    // 1.0 参考线
    if lo < 1.0 && hi > 1.0 {
        let y = y_of(1.0);
        painter.line_segment(
            [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
            Stroke::new(1.0, BORDER_HI),
        );
    }

    x_dates(&painter, plot, dates, 5);

    let mut hovered = None;
    if let Some(pos) = resp.hover_pos() {
        if plot.contains(pos) {
            let frac = ((pos.x - plot.left()) / plot.width()).clamp(0.0, 1.0) as f64;
            let idx = ((frac * (n - 1) as f64).round() as usize).min(n - 1);
            hovered = Some(idx);
            let x = x_of(idx);
            painter.line_segment(
                [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
                Stroke::new(1.0, CROSSHAIR),
            );
            let mut lines: Vec<(String, Color32)> = vec![(date_full(dates[idx]), MUTED)];
            if nav[idx].is_finite() {
                let y = y_of(nav[idx]);
                painter.circle_filled(Pos2::new(x, y), 3.5, CURVE);
                lines.push((
                    format!("策略  {:+.2}%   净值 {:.4}", (nav[idx] - 1.0) * 100.0, nav[idx]),
                    CURVE,
                ));
            }
            if bench[idx].is_finite() {
                let y = y_of(bench[idx]);
                painter.circle_filled(Pos2::new(x, y), 3.5, BENCH);
                lines.push((
                    format!("沪深300  {:+.2}%   净值 {:.4}", (bench[idx] - 1.0) * 100.0, bench[idx]),
                    BENCH,
                ));
                if nav[idx].is_finite() {
                    let ex = (nav[idx] - bench[idx]) * 100.0;
                    lines.push((format!("超额  {:+.2}%", ex), sign_color(ex)));
                }
            }
            tooltip(&painter, rect, pos, &lines);
        }
    }
    hovered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimate_caps_points_and_preserves_extrema() {
        let plot = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(200.0, 100.0));
        let n = 8795usize;
        let vals: Vec<f64> = (0..n)
            .map(|i| (i as f64 * 0.013).sin() + i as f64 * 0.0001)
            .collect();
        let y_of = |v: f64| 100.0 - v as f32 * 10.0;
        let pts = decimate_series(plot, &vals, &y_of);
        assert!(pts.len() >= 2 && pts.len() <= 2 * 201);
        assert!(pts.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
        // 全序列最高点必须保留在抽稀结果中（净值/回撤峰值不会因降采样丢失）。
        let max_v = vals.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let expected_y = y_of(max_v);
        assert!(pts.iter().any(|p| (p.y - expected_y).abs() < 1e-3));
        // 短序列直接全量返回。
        let short = [1.0, f64::NAN, 1.2, 1.1];
        let sp = decimate_series(plot, &short, &y_of);
        assert_eq!(sp.len(), 3);
    }
}

// ---------- 分时图 ----------

/// 分时走势（价格线 + 均价线 + 昨收虚线）。`times` 与 `prices` 等长，`avg` 可缺省。
/// 返回鼠标悬停的 bar 下标。
pub fn draw_intraday(
    ui: &mut Ui,
    times: &[String],
    prices: &[f64],
    avg: &[f64],
    prev_close: Option<f64>,
    height: f32,
) -> Option<usize> {
    let width = ui.available_width().max(240.0);
    let (resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = resp.rect;
    let n = prices.len();
    if n < 2 {
        return None;
    }
    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 56.0, rect.top() + 24.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 22.0),
    );
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for i in 0..n {
        if prices[i].is_finite() {
            lo = lo.min(prices[i]);
            hi = hi.max(prices[i]);
        }
        if let Some(a) = avg.get(i) {
            if a.is_finite() {
                lo = lo.min(*a);
                hi = hi.max(*a);
            }
        }
    }
    if let Some(pc) = prev_close {
        if pc.is_finite() {
            lo = lo.min(pc);
            hi = hi.max(pc);
        }
    }
    if !lo.is_finite() || !hi.is_finite() {
        return None;
    }
    if !(hi > lo) {
        hi = lo + 0.01;
    }
    let pad = ((hi - lo) * 0.08).max(hi.abs() * 0.0005);
    let (lo, hi) = (lo - pad, hi + pad);
    let span = hi - lo;
    let x_of = |i: usize| plot.left() + plot.width() * i as f32 / (n - 1) as f32;
    let y_of = |v: f64| plot.bottom() - plot.height() * ((v - lo) / span) as f32;

    legend_item(
        &painter,
        Pos2::new(rect.left() + 6.0, rect.top() + 10.0),
        CURVE,
        "价格",
    );
    legend_item(
        &painter,
        Pos2::new(
            rect.left() + 6.0 + legend_width("价格"),
            rect.top() + 10.0,
        ),
        MA20,
        "均价",
    );
    if let Some(pc) = prev_close {
        if pc.is_finite() {
            let pos = Pos2::new(
                rect.left() + 6.0 + legend_width("价格") + legend_width("均价"),
                rect.top() + 10.0,
            );
            dashed_line(
                &painter,
                &[pos, Pos2::new(pos.x + 14.0, pos.y)],
                Stroke::new(1.5, BENCH),
                3.0,
                2.0,
            );
            painter.text(
                Pos2::new(pos.x + 19.0, pos.y),
                Align2::LEFT_CENTER,
                "昨收",
                FontId::proportional(11.0),
                MUTED,
            );
        }
    }

    y_grid(&painter, plot, lo, hi, 4, &|v| format!("{:.2}", v));

    let fill = tint(CURVE, 18);
    fill_columns(&painter, plot, n, plot.bottom(), fill, &|i| {
        if prices[i].is_finite() {
            Some(y_of(prices[i]))
        } else {
            None
        }
    });

    if let Some(pc) = prev_close {
        if pc.is_finite() {
            let y = y_of(pc);
            dashed_line(
                &painter,
                &[Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
                Stroke::new(1.0, BENCH),
                4.0,
                3.0,
            );
        }
    }

    let avg_pts: Vec<Pos2> = (0..n)
        .filter(|&i| avg.get(i).map(|v| v.is_finite()).unwrap_or(false))
        .map(|i| Pos2::new(x_of(i), y_of(avg[i])))
        .collect();
    if avg_pts.len() >= 2 {
        painter.add(Shape::line(avg_pts, Stroke::new(1.4, MA20)));
    }
    let pts: Vec<Pos2> = (0..n)
        .filter(|&i| prices[i].is_finite())
        .map(|i| Pos2::new(x_of(i), y_of(prices[i])))
        .collect();
    if pts.len() >= 2 {
        painter.add(Shape::line(pts, Stroke::new(1.8, CURVE)));
    }

    let ticks = 4usize;
    for k in 0..=ticks {
        let idx = (((k as f64 / ticks as f64) * (n - 1) as f64).round() as usize).min(n - 1);
        let x = x_of(idx);
        let align = if k == 0 {
            Align2::LEFT_TOP
        } else if k == ticks {
            Align2::RIGHT_TOP
        } else {
            Align2::CENTER_TOP
        };
        let label = times.get(idx).map(|s| s.as_str()).unwrap_or("");
        painter.text(
            Pos2::new(x, plot.bottom() + 6.0),
            align,
            label,
            FontId::monospace(10.5),
            MUTED,
        );
    }

    let mut hovered = None;
    if let Some(pos) = resp.hover_pos() {
        if plot.contains(pos) {
            let frac = ((pos.x - plot.left()) / plot.width()).clamp(0.0, 1.0) as f64;
            let idx = ((frac * (n - 1) as f64).round() as usize).min(n - 1);
            hovered = Some(idx);
            let x = x_of(idx);
            painter.line_segment(
                [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
                Stroke::new(1.0, CROSSHAIR),
            );
            let mut lines: Vec<(String, Color32)> =
                vec![(times.get(idx).cloned().unwrap_or_default(), MUTED)];
            if prices[idx].is_finite() {
                let y = y_of(prices[idx]);
                painter.circle_filled(Pos2::new(x, y), 3.5, CURVE);
                let pct = prev_close
                    .filter(|pc| *pc > 0.0)
                    .map(|pc| (prices[idx] / pc - 1.0) * 100.0);
                let txt = match pct {
                    Some(p) => format!("价格 {:.2}  {:+.2}%", prices[idx], p),
                    None => format!("价格 {:.2}", prices[idx]),
                };
                lines.push((txt, sign_color(pct.unwrap_or(0.0))));
            }
            if let Some(a) = avg.get(idx) {
                if a.is_finite() {
                    painter.circle_filled(Pos2::new(x, y_of(*a)), 3.0, MA20);
                    lines.push((format!("均价 {:.2}", a), MA20));
                }
            }
            tooltip(&painter, rect, pos, &lines);
        }
    }
    hovered
}

// ---------- 回撤 ----------

pub fn draw_drawdown(ui: &mut Ui, dates: &[Date], dd: &[f64], max_idx: usize, height: f32) {
    let width = ui.available_width().max(240.0);
    let (_resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = _resp.rect;
    let n = dd.len();
    if n < 2 {
        return;
    }
    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 56.0, rect.top() + 6.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 22.0),
    );
    let mut lo = 0.0f64;
    for &v in dd {
        if v.is_finite() {
            lo = lo.min(v);
        }
    }
    if lo >= 0.0 {
        lo = -0.01;
    }
    let hi = 0.0f64;
    let lo = lo * 1.15;
    let span = hi - lo;
    let x_of = |i: usize| plot.left() + plot.width() * i as f32 / (n - 1) as f32;
    let y_of = |v: f64| plot.bottom() - plot.height() * ((v - lo) / span) as f32;

    y_grid(&painter, plot, lo, hi, 3, &|v| format!("{:.1}%", v * 100.0));

    let pts = decimate_series(plot, dd, &y_of);
    fill_area_mesh(&painter, &pts, y_of(0.0), tint(UP, 34));
    if pts.len() >= 2 {
        painter.add(Shape::line(pts, Stroke::new(1.4, UP)));
    }
    if max_idx < n && dd[max_idx].is_finite() && dd[max_idx] < 0.0 {
        let p = Pos2::new(x_of(max_idx), y_of(dd[max_idx]));
        painter.circle_filled(p, 3.5, Color32::WHITE);
        let txt = format!("最大回撤 {:.2}%", dd[max_idx] * 100.0);
        let g = painter.layout_no_wrap(txt, FontId::monospace(11.0), UP);
        let mut tx = p.x + 8.0;
        if tx + g.size().x > plot.right() - 4.0 {
            tx = p.x - 8.0 - g.size().x;
        }
        let ty = (p.y - g.size().y - 2.0).max(plot.top() + 2.0);
        painter.galley(Pos2::new(tx, ty), g, UP);
    }
    x_dates(&painter, plot, dates, 5);
}

// ---------- 每日盈亏柱 ----------

pub fn draw_pnl_bars(ui: &mut Ui, dates: &[Date], values: &[f64], height: f32) {
    let width = ui.available_width().max(200.0);
    let (resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = resp.rect;
    let n = values.len();
    if n == 0 {
        return;
    }
    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 56.0, rect.top() + 8.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 22.0),
    );
    // 按像素列聚合
    let cols = (plot.width() / 3.0).max(4.0) as usize;
    let mut agg = vec![0.0f64; cols];
    for (i, v) in values.iter().enumerate() {
        let c = (i as f64 / n as f64 * cols as f64) as usize;
        if c < cols && v.is_finite() {
            agg[c] += *v;
        }
    }
    let mut lo = 0.0f64;
    let mut hi = 0.0f64;
    for &v in &agg {
        lo = lo.min(v);
        hi = hi.max(v);
    }
    if hi <= lo {
        hi = lo + 1.0;
    }
    let pad = (hi - lo) * 0.1;
    let (lo, hi) = (lo - pad, hi + pad);
    let span = hi - lo;
    let y_of = |v: f64| plot.bottom() - plot.height() * ((v - lo) / span) as f32;

    y_grid(&painter, plot, lo, hi, 2, &|v| fmt_money(v));
    let y0 = y_of(0.0);
    painter.line_segment(
        [Pos2::new(plot.left(), y0), Pos2::new(plot.right(), y0)],
        Stroke::new(1.0, BORDER_HI),
    );
    let cw = plot.width() / cols as f32;
    for (c, &v) in agg.iter().enumerate() {
        let x = plot.left() + c as f32 * cw;
        let y = y_of(v);
        let color = if v >= 0.0 { UP } else { DOWN };
        let r = Rect::from_min_max(
            Pos2::new(x + cw * 0.12, y.min(y0)),
            Pos2::new(x + cw * 0.88, y.max(y0)),
        );
        painter.rect_filled(r, CornerRadius::same(0), color);
    }
    x_dates(&painter, plot, dates, 5);
    if let Some(pos) = resp.hover_pos() {
        if plot.contains(pos) {
            let frac = ((pos.x - plot.left()) / plot.width()).clamp(0.0, 1.0) as f64;
            let idx = ((frac * (n - 1) as f64).round() as usize).min(n - 1);
            let v = values[idx];
            tooltip(
                &painter,
                rect,
                pos,
                &[
                    (date_full(dates[idx]), MUTED),
                    (format!("当日盈亏 {}", fmt_money(v)), sign_color(v)),
                ],
            );
        }
    }
}

// ---------- 买卖金额柱 ----------

pub fn draw_trade_bars(
    ui: &mut Ui,
    dates: &[Date],
    buys: &[f64],
    sells: &[f64],
    height: f32,
) {
    let width = ui.available_width().max(200.0);
    let (resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = resp.rect;
    let n = buys.len();
    if n == 0 {
        return;
    }
    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 56.0, rect.top() + 20.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 22.0),
    );
    legend_item(&painter, Pos2::new(rect.left() + 6.0, rect.top() + 9.0), UP, "买入");
    legend_item(
        &painter,
        Pos2::new(rect.left() + 6.0 + legend_width("买入"), rect.top() + 9.0),
        DOWN,
        "卖出",
    );
    let cols = (plot.width() / 3.0).max(4.0) as usize;
    let mut agg_b = vec![0.0f64; cols];
    let mut agg_s = vec![0.0f64; cols];
    for i in 0..n {
        let c = (i as f64 / n as f64 * cols as f64) as usize;
        if c < cols {
            if buys[i].is_finite() {
                agg_b[c] += buys[i];
            }
            if sells[i].is_finite() {
                agg_s[c] += sells[i];
            }
        }
    }
    let mut hi = 0.0f64;
    for c in 0..cols {
        hi = hi.max(agg_b[c]).max(agg_s[c]);
    }
    if hi <= 0.0 {
        hi = 1.0;
    }
    let hi = hi * 1.12;
    let y_of = |v: f64| plot.bottom() - plot.height() * (v / hi) as f32;
    y_grid(&painter, plot, 0.0, hi, 2, &|v| fmt_money(v));
    let y0 = plot.bottom();
    let cw = plot.width() / cols as f32;
    for c in 0..cols {
        let x = plot.left() + c as f32 * cw;
        if agg_b[c] > 0.0 {
            let r = Rect::from_min_max(
                Pos2::new(x + cw * 0.12, y_of(agg_b[c])),
                Pos2::new(x + cw * 0.48, y0),
            );
            painter.rect_filled(r, CornerRadius::same(0), UP);
        }
        if agg_s[c] > 0.0 {
            let r = Rect::from_min_max(
                Pos2::new(x + cw * 0.52, y_of(agg_s[c])),
                Pos2::new(x + cw * 0.88, y0),
            );
            painter.rect_filled(r, CornerRadius::same(0), DOWN);
        }
    }
    x_dates(&painter, plot, dates, 5);
    if let Some(pos) = resp.hover_pos() {
        if plot.contains(pos) {
            let frac = ((pos.x - plot.left()) / plot.width()).clamp(0.0, 1.0) as f64;
            let idx = ((frac * (n - 1) as f64).round() as usize).min(n - 1);
            tooltip(
                &painter,
                rect,
                pos,
                &[
                    (date_full(dates[idx]), MUTED),
                    (format!("买入 {}", fmt_money(buys[idx])), UP),
                    (format!("卖出 {}", fmt_money(sells[idx])), DOWN),
                ],
            );
        }
    }
}

// ---------- 个股 K 线 ----------

// ---------- 实验卡迷你走势 ----------

/// 迷你净值走势（sparkline）：无坐标轴、无网格，只描一条策略净值折线。
/// 用于运行记录列表卡片的指标行右侧，宽度固定、高度约 26–30px。
pub fn sparkline(ui: &mut Ui, values: &[f64], width: f32, height: f32, color: Color32) {
    let (resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = resp.rect;
    let n = values.len();
    if n < 2 {
        return;
    }
    let finite: Vec<(usize, f64)> = values
        .iter()
        .enumerate()
        .filter(|(_, v)| v.is_finite())
        .map(|(i, v)| (i, *v))
        .collect();
    if finite.len() < 2 {
        return;
    }
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for (_, v) in &finite {
        lo = lo.min(*v);
        hi = hi.max(*v);
    }
    if !(hi > lo) {
        hi = lo + 0.01;
    }
    let pad_y = 3.0;
    let denom = (n - 1).max(1) as f32;
    let x_of = |i: usize| rect.left() + rect.width() * i as f32 / denom;
    let y_of = |v: f64| {
        rect.bottom()
            - pad_y
            - (rect.height() - pad_y * 2.0).max(1.0) * ((v - lo) / (hi - lo)) as f32
    };
    let pts: Vec<Pos2> = finite
        .iter()
        .map(|(i, v)| Pos2::new(x_of(*i), y_of(*v)))
        .collect();
    painter.add(Shape::line(pts, Stroke::new(1.6, color)));
}

// ---------- 月度收益 ----------

/// 由日期 + 净值序列聚合出 (YYYY-MM, 当月收益率)。
pub fn monthly_returns(dates: &[Date], equity: &[f64]) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> = Vec::new();
    let mut last_close = f64::NAN;
    let mut cur_key = String::new();
    let mut month_start = f64::NAN;
    for i in 0..dates.len().min(equity.len()) {
        if !equity[i].is_finite() {
            continue;
        }
        let s = format_date(dates[i]);
        if s.len() < 7 {
            continue;
        }
        let key = s[0..7].to_string();
        if key != cur_key {
            if !cur_key.is_empty() && last_close.is_finite() && month_start.is_finite() {
                out.push((cur_key.clone(), last_close / month_start - 1.0));
            }
            cur_key = key;
            month_start = if last_close.is_finite() {
                last_close
            } else {
                equity[i]
            };
        }
        last_close = equity[i];
    }
    if !cur_key.is_empty() && last_close.is_finite() && month_start.is_finite() {
        out.push((cur_key, last_close / month_start - 1.0));
    }
    out
}

/// 月度收益柱：正红负绿（A 股习惯），零轴 + 百分比网格。
pub fn draw_monthly_bars(ui: &mut Ui, months: &[(String, f64)], height: f32) {
    let width = ui.available_width().max(240.0);
    let (resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = resp.rect;
    let n = months.len();
    if n == 0 {
        return;
    }
    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 56.0, rect.top() + 12.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 22.0),
    );
    let mut lo = 0.0f64;
    let mut hi = 0.0f64;
    for (_, v) in months {
        if v.is_finite() {
            lo = lo.min(*v);
            hi = hi.max(*v);
        }
    }
    if hi <= lo {
        hi = lo + 0.01;
    }
    let pad = (hi - lo) * 0.12;
    let (lo, hi) = (lo - pad, hi + pad);
    let span = hi - lo;
    let y_of = |v: f64| plot.bottom() - plot.height() * ((v - lo) / span) as f32;
    y_grid(&painter, plot, lo, hi, 3, &|v| format!("{:+.1}%", v * 100.0));
    let y0 = y_of(0.0);
    painter.line_segment(
        [Pos2::new(plot.left(), y0), Pos2::new(plot.right(), y0)],
        Stroke::new(1.0, BORDER_HI),
    );
    let slot = plot.width() / n as f32;
    let bw = (slot * 0.62).clamp(2.0, 26.0);
    for (i, (_, v)) in months.iter().enumerate() {
        if !v.is_finite() {
            continue;
        }
        let cx = plot.left() + slot * (i as f32 + 0.5);
        let y = y_of(*v);
        let color = if *v >= 0.0 { UP } else { DOWN };
        let (top, bot) = if *v >= 0.0 { (y, y0) } else { (y0, y) };
        let r = Rect::from_min_max(
            Pos2::new(cx - bw * 0.5, top),
            Pos2::new(cx + bw * 0.5, bot.max(top + 1.0)),
        );
        painter.rect_filled(r, CornerRadius::same(1), color);
    }
    let step = ((n as f32) / 6.0).ceil().max(1.0) as usize;
    let mut i = 0usize;
    while i < n {
        let cx = plot.left() + slot * (i as f32 + 0.5);
        painter.text(
            Pos2::new(cx, plot.bottom() + 6.0),
            Align2::CENTER_TOP,
            months[i].0.as_str(),
            FontId::monospace(10.5),
            MUTED,
        );
        i += step;
    }
}

// ---------- 个股 K 线 ----------

pub fn draw_candles(ui: &mut Ui, chart: &SymbolChart, height: f32) -> Option<usize> {
    let width = ui.available_width().max(300.0);
    let (resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = resp.rect;
    let n = chart.dates.len();
    if n < 2 {
        return None;
    }
    let has_vol = height >= 260.0;
    let vol_h = if has_vol { (height * 0.18).clamp(40.0, 90.0) } else { 0.0 };
    let price_plot = Rect::from_min_max(
        Pos2::new(rect.left() + 62.0, rect.top() + 24.0),
        Pos2::new(
            rect.right() - 10.0,
            rect.bottom() - 22.0 - if has_vol { vol_h + 8.0 } else { 0.0 },
        ),
    );
    let vol_plot = Rect::from_min_max(
        Pos2::new(rect.left() + 62.0, price_plot.bottom() + 8.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 22.0),
    );

    // 均线
    let ma = |w: usize| -> Vec<f64> {
        let mut out = vec![f64::NAN; n];
        let mut sum = 0.0;
        for i in 0..n {
            sum += chart.close[i];
            if i >= w {
                sum -= chart.close[i - w];
            }
            if i + 1 >= w {
                out[i] = sum / w as f64;
            }
        }
        out
    };
    let ma5 = ma(5);
    let ma20 = ma(20);

    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for i in 0..n {
        for v in [chart.low[i], chart.high[i], ma5[i], ma20[i]] {
            if v.is_finite() {
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
    }
    if !lo.is_finite() || !hi.is_finite() {
        return None;
    }
    if !(hi > lo) {
        hi = lo + 1.0;
    }
    let pad = (hi - lo) * 0.08;
    let (lo, hi) = (lo - pad, hi + pad);
    let span = hi - lo;
    let step = price_plot.width() / n as f32;
    let x_of = |i: usize| price_plot.left() + step * (i as f32 + 0.5);
    let y_of = |v: f64| price_plot.bottom() - price_plot.height() * ((v - lo) / span) as f32;

    // 图例
    legend_item(&painter, Pos2::new(rect.left() + 6.0, rect.top() + 10.0), CURVE, "MA5");
    legend_item(
        &painter,
        Pos2::new(rect.left() + 6.0 + legend_width("MA5"), rect.top() + 10.0),
        MA20,
        "MA20",
    );
    painter.text(
        Pos2::new(rect.right() - 10.0, rect.top() + 10.0),
        Align2::RIGHT_CENTER,
        format!("{}  ·  {} 根K线（前复权）", chart.symbol, n),
        FontId::proportional(11.0),
        MUTED,
    );

    y_grid(&painter, price_plot, lo, hi, 4, &|v| format!("{:.2}", v));

    let body_w = (step * 0.62).clamp(1.2, 9.0);
    for i in 0..n {
        let x = x_of(i);
        let up = chart.close[i] >= chart.open[i];
        let color = if up { UP } else { DOWN };
        // 影线
        painter.line_segment(
            [
                Pos2::new(x, y_of(chart.high[i])),
                Pos2::new(x, y_of(chart.low[i])),
            ],
            Stroke::new(1.0, color),
        );
        // 实体
        let yo = y_of(chart.open[i]);
        let yc = y_of(chart.close[i]);
        let (top, bot) = (yo.min(yc), yo.max(yc));
        let body = Rect::from_min_max(
            Pos2::new(x - body_w * 0.5, top),
            Pos2::new(x + body_w * 0.5, bot.max(top + 1.0)),
        );
        painter.rect_filled(body, CornerRadius::same(0), color);
    }
    // 均线
    let m5: Vec<Pos2> = (0..n)
        .filter(|&i| ma5[i].is_finite())
        .map(|i| Pos2::new(x_of(i), y_of(ma5[i])))
        .collect();
    if m5.len() >= 2 {
        painter.add(Shape::line(m5, Stroke::new(1.3, CURVE)));
    }
    let m20: Vec<Pos2> = (0..n)
        .filter(|&i| ma20[i].is_finite())
        .map(|i| Pos2::new(x_of(i), y_of(ma20[i])))
        .collect();
    if m20.len() >= 2 {
        painter.add(Shape::line(m20, Stroke::new(1.3, MA20)));
    }
    // 买卖点
    for t in &chart.trades {
        if t.idx >= n {
            continue;
        }
        let x = x_of(t.idx);
        if t.buy {
            let y = y_of(chart.low[t.idx]) + 8.0;
            let pts = vec![
                Pos2::new(x, y - 6.0),
                Pos2::new(x - 5.0, y + 3.0),
                Pos2::new(x + 5.0, y + 3.0),
            ];
            painter.add(Shape::convex_polygon(pts, UP, Stroke::NONE));
            painter.text(
                Pos2::new(x, y + 12.0),
                Align2::CENTER_CENTER,
                "B",
                FontId::monospace(10.5),
                UP,
            );
        } else {
            let y = y_of(chart.high[t.idx]) - 8.0;
            let pts = vec![
                Pos2::new(x, y + 6.0),
                Pos2::new(x - 5.0, y - 3.0),
                Pos2::new(x + 5.0, y - 3.0),
            ];
            painter.add(Shape::convex_polygon(pts, DOWN, Stroke::NONE));
            painter.text(
                Pos2::new(x, y - 12.0),
                Align2::CENTER_CENTER,
                "S",
                FontId::monospace(10.5),
                DOWN,
            );
        }
    }

    // 成交量
    if has_vol {
        let vmax = chart.volume.iter().cloned().fold(0.0f64, f64::max).max(1.0);
        for i in 0..n {
            let x = x_of(i);
            let up = chart.close[i] >= chart.open[i];
            let color = if up {
                tint(UP, 150)
            } else {
                tint(DOWN, 150)
            };
            let h = (chart.volume[i] / vmax) as f32 * (vol_plot.height() - 4.0);
            let r = Rect::from_min_max(
                Pos2::new(x - body_w * 0.5, vol_plot.bottom() - h),
                Pos2::new(x + body_w * 0.5, vol_plot.bottom()),
            );
            painter.rect_filled(r, CornerRadius::same(0), color);
        }
        painter.text(
            Pos2::new(vol_plot.left() - 8.0, vol_plot.top() + 6.0),
            Align2::RIGHT_CENTER,
            fmt_money(vmax),
            FontId::monospace(10.0),
            MUTED,
        );
        painter.text(
            Pos2::new(vol_plot.left() - 8.0, vol_plot.bottom() - 4.0),
            Align2::RIGHT_CENTER,
            "量",
            FontId::proportional(10.0),
            MUTED,
        );
    }

    // 横轴日期（按图宽收敛刻度数，窄图不压字）
    let x_ticks = ((price_plot.width() / 90.0).floor() as usize).clamp(2, 5);
    for k in 0..=x_ticks {
        let idx =
            (((k as f64 / x_ticks as f64) * (n - 1) as f64).round() as usize).min(n - 1);
        let x = x_of(idx);
        let align = if k == 0 {
            Align2::LEFT_TOP
        } else if k == x_ticks {
            Align2::RIGHT_TOP
        } else {
            Align2::CENTER_TOP
        };
        painter.text(
            Pos2::new(x, rect.bottom() - 18.0),
            align,
            date_label(chart.dates[idx]),
            FontId::monospace(10.5),
            MUTED,
        );
    }

    // 悬停
    let mut hovered = None;
    if let Some(pos) = resp.hover_pos() {
        if price_plot.contains(pos) {
            let idx = (((pos.x - price_plot.left()) / step).floor() as isize)
                .clamp(0, n as isize - 1) as usize;
            hovered = Some(idx);
            let x = x_of(idx);
            painter.line_segment(
                [
                    Pos2::new(x, price_plot.top()),
                    Pos2::new(x, price_plot.bottom()),
                ],
                Stroke::new(1.0, CROSSHAIR),
            );
            let chg = if idx > 0 && chart.close[idx - 1] > 0.0 {
                chart.close[idx] / chart.close[idx - 1] - 1.0
            } else {
                0.0
            };
            let lines = vec![
                (date_full(chart.dates[idx]), MUTED),
                (
                    format!(
                        "开 {:.2}  高 {:.2}",
                        chart.open[idx], chart.high[idx]
                    ),
                    TEXT,
                ),
                (
                    format!(
                        "低 {:.2}  收 {:.2}",
                        chart.low[idx], chart.close[idx]
                    ),
                    TEXT,
                ),
                (format!("涨跌 {:+.2}%", chg * 100.0), sign_color(chg)),
                (format!("成交量 {}", fmt_money(chart.volume[idx])), MUTED),
            ];
            tooltip(&painter, rect, pos, &lines);
        }
    }
    hovered
}
