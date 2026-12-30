//! 主题与排版：把 `Options` 的深浅色、字号、行高一次性应用到 egui，
//! 并给手写绘制代码提供统一的调色板与单位换算。
//!
//! ## 为什么需要调色板
//!
//! 主界面（browser/viewer）大量使用 `painter.rect_filled/text` 手绘，颜色来自
//! 模块顶部的固定浅色常量。本模块提供两层转换办法：
//!
//! 1. **语义槽位**：[`palette`] 返回 [`Palette`]，字段按用途命名（bg/text/accent/
//!    selected…）。浅色槽位沿用原常量；中性色（正文/边框）深色值由 [`invert`]
//!    等亮度反色生成，强调色与层背景另行人工校准，保证层级排序不翻转。
//! 2. **兜底换算**：模块里来不及逐个配色的固定浅色常量交给
//!    [`Palette::adapt`] / [`ensure_contrast`]，按当前模式自动提亮或压暗到
//!    对比度 ≥ 3:1，绝不会出现深色底上深色字。
//!
//! ## 调用方式
//!
//! - App 启动时以及每次应用设置后调用一次 [`apply`]；它设置全局 `Visuals`、
//!   间距、按字号缩放的 `pixels_per_point`，并把行高/图片适应写入
//!   `ctx` 供各模块读取。**不要**每帧调用——eframe 每帧可能重设
//!   `pixels_per_point`，主循环末尾应改调零开销的 [`sync_scale`]。
//! - 每帧绘制前用 [`Palette::current`] 取当前调色板（跟随 `apply` 写入的
//!   全局 `Visuals`，未设置过时回退浅色），用它替换固定颜色常量；
//!   行高经 [`row_height`] 读取（与 `FontId` 同为 egui 点），
//!   自动跟随「外观」设置与字号缩放。
//! - egui 内置控件（复选框、弹出菜单、输入框）由 `apply` 设置的全局
//!   `Visuals` 自动换色，浏览区因此整体跟随主题。

use eframe::egui::{self, Color32, Stroke, style::ScrollStyle};

// 根模块由 newzip-gui.rs 用 `#[path]` 声明；兄弟桌面模块经 `crate::` 引用。
use crate::options::Options;

/// 行高写入 `Context::data` 的键（egui 点）。
pub const ROW_HEIGHT_KEY: &str = "newzip.theme.row_height";
/// 表头 / 目录树行高键（行高 + 1 点）。
pub const TREE_HEIGHT_KEY: &str = "newzip.theme.tree_height";
/// 图片查看器“适应窗口”开关键。
pub const VIEWER_FIT_KEY: &str = "newzip.theme.viewer_fit";
/// 字号比例（相对 14px 基准）键：平台每帧重设 `pixels_per_point` 时由
/// [`sync_scale`] 按它重新放大，保证字号设置持续生效。
pub const FONT_SCALE_KEY: &str = "newzip.theme.font_scale";
/// 详情行高与树/表头行高的固定差值（点）。
const HEADER_EXTRA: f32 = 1.0;
/// 行高设置的合法区间（egui 点）。
const ROW_MIN: f32 = 18.0;
const ROW_MAX: f32 = 96.0;
/// 自动换算要求的最低文本对比度（WCAG 大字号档）。
const MIN_CONTRAST: f32 = 3.0;

/// 手写绘制用的语义调色板。字段按用途命名：模块只引用字段名，
/// 不感知当前深浅，新增界面不必再写死颜色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// 是否深色模式。
    pub dark: bool,
    /// 主背景（列表底、窗口面板）。
    pub bg: Color32,
    /// 次级面板背景（表头、底栏、凸起控件）。
    pub panel: Color32,
    /// 卡片 / 画布背景。
    pub surface: Color32,
    /// 主文本（标题、目录名、当前项）。
    pub text: Color32,
    /// 正文文本（文件名，比标题略浅）。
    pub body: Color32,
    /// 次级文本（数值列、说明）。
    pub text_muted: Color32,
    /// 极弱文本（占位提示、禁用）。
    pub text_faint: Color32,
    /// 强调色（链接、当前项标记、主按钮）。
    pub accent: Color32,
    /// 边框。
    pub border: Color32,
    /// 行间分隔线（比 border 更弱）。
    pub separator: Color32,
    /// 斑马纹行底色。
    pub stripe: Color32,
    /// 悬停底色。
    pub hover: Color32,
    /// 选中底色。
    pub selected: Color32,
    /// 强调色之上的文字（主按钮文本）。
    pub on_accent: Color32,
    /// 错误文本。
    pub error: Color32,
    /// 成功 / 完成文本。
    pub success: Color32,
    /// 提醒条底色 / 边线 / 文字。
    pub warn_bg: Color32,
    pub warn_edge: Color32,
    pub warn_ink: Color32,
    /// 模态遮罩（半透明）。
    pub scrim: Color32,
}

impl Default for Palette {
    fn default() -> Self {
        palette(false)
    }
}

impl Palette {
    /// 当前生效的主题：`apply` 已写入全局 `Visuals` 时跟随它，
    /// 未设置过（单测、非 GUI 路径）回退浅色。只读取 `dark_mode` 位，
    /// 可安全地在每帧、每行绘制中反复调用；切换主题后无需重建任何状态。
    pub fn current(ctx: &egui::Context) -> Self {
        // egui 0.33 的 `Context` 没有 `options`；当前样式直接读 `ctx.style()`。
        let dark = ctx.style().visuals.dark_mode;
        palette(dark)
    }

    /// 把只配了浅色的固定常量换算到当前模式：深色模式提亮到可读，
    /// 浅色模式原样返回。适合图标等以浅色定义、但需要跟随主题的颜色。
    pub fn adapt(&self, light: Color32) -> Color32 {
        if self.dark {
            self.ensure_contrast(light)
        } else {
            light
        }
    }

    /// 相对当前列表背景校正文本对比度（深色提亮、浅色压暗，达标即返回）。
    pub fn ensure_contrast(&self, color: Color32) -> Color32 {
        ensure_contrast(color, self.bg)
    }
}

/// 等亮度反色：逐通道 `255 - v`，两次套用回到原色。
/// 适合文本与中性底色；高饱和色（品牌蓝）反色后会变成补色，
/// 那种槽位在 [`palette`] 里直接给深色值而不是用本函数。
pub fn invert(color: Color32) -> Color32 {
    Color32::from_rgb(255 - color.r(), 255 - color.g(), 255 - color.b())
}

/// 相对亮度（sRGB 简化，gamma≈2）。
pub fn luminance(color: Color32) -> f32 {
    let lin = |v: u8| {
        let s = f32::from(v) / 255.0;
        s * s
    };
    0.2126 * lin(color.r()) + 0.7152 * lin(color.g()) + 0.0722 * lin(color.b())
}

/// WCAG 对比度，范围 1..=21。
pub fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let (x, y) = (luminance(a), luminance(b));
    let (hi, lo) = if x >= y { (x, y) } else { (y, x) };
    (hi + 0.05) / (lo + 0.05)
}

/// 把 `color` 向黑 / 白方向提纯（保持色相比例），直到与 `bg` 的对比度
/// 达到 [`MIN_CONTRAST`]。已达标原样返回；大面积填充色（亮度接近背景）
/// 几乎不会被改动，文本色则保证可读。
pub fn ensure_contrast(color: Color32, bg: Color32) -> Color32 {
    if contrast_ratio(color, bg) >= MIN_CONTRAST {
        return color;
    }
    let toward_white = contrast_ratio(Color32::WHITE, bg) >= contrast_ratio(Color32::BLACK, bg);
    let target = if toward_white { 255.0_f32 } else { 0.0_f32 };
    let mut out = color;
    for _ in 0..24 {
        let mix = |v: u8| -> u8 { (f32::from(v) * 0.72 + target * 0.28).round() as u8 };
        out = Color32::from_rgba_premultiplied(mix(out.r()), mix(out.g()), mix(out.b()), out.a());
        if contrast_ratio(out, bg) >= MIN_CONTRAST {
            break;
        }
    }
    out
}

/// 浅深两套调色板。浅色槽位与 browser.rs/viewer.rs 的原固定常量一致；
/// 深色槽位：中性文本 / 边框用 [`invert`] 等亮度反色，背景与强调色
/// 人工校准（保留品牌蓝、拉开层级），保证换主题后浏览区依旧清晰。
pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            dark: true,
            bg: Color32::from_rgb(0x16, 0x1C, 0x23),
            panel: Color32::from_rgb(0x1D, 0x24, 0x2D),
            surface: Color32::from_rgb(0x20, 0x28, 0x32),
            // 中性色：等亮度反色（原 NAVY / BODY / 0x5E6E7E / 0xB4 灰）。
            text: invert(Color32::from_rgb(0x1B, 0x2B, 0x3C)),
            body: invert(Color32::from_rgb(0x2B, 0x35, 0x40)),
            text_muted: invert(Color32::from_rgb(0x5E, 0x6E, 0x7E)),
            text_faint: invert(Color32::from_gray(0x9A)),
            border: invert(Color32::from_rgb(0xDF, 0xE6, 0xEE)),
            // 层级 / 强调色：不反色，人工保持色相。
            accent: Color32::from_rgb(0x58, 0xA6, 0xFF),
            separator: Color32::from_rgb(0x2A, 0x31, 0x3B),
            stripe: Color32::from_rgb(0x1A, 0x20, 0x27),
            hover: Color32::from_rgb(0x25, 0x32, 0x42),
            selected: Color32::from_rgb(0x2B, 0x44, 0x60),
            on_accent: Color32::from_rgb(0x0B, 0x16, 0x21),
            error: Color32::from_rgb(0xF0, 0x6E, 0x7E),
            success: Color32::from_rgb(0x3F, 0xC1, 0xA5),
            warn_bg: Color32::from_rgb(0x3A, 0x30, 0x18),
            warn_edge: Color32::from_rgb(0x8A, 0x6D, 0x2F),
            warn_ink: Color32::from_rgb(0xF0, 0xC9, 0x6A),
            scrim: Color32::from_rgba_unmultiplied(2, 5, 9, 150),
        }
    } else {
        Palette {
            dark: false,
            bg: Color32::WHITE,
            panel: Color32::from_rgb(0xF7, 0xFA, 0xFD),
            surface: Color32::from_rgb(0xF6, 0xFA, 0xFF),
            text: Color32::from_rgb(0x1B, 0x2B, 0x3C),
            body: Color32::from_rgb(0x2B, 0x35, 0x40),
            text_muted: Color32::from_rgb(0x5E, 0x6E, 0x7E),
            text_faint: Color32::from_gray(0x9A),
            accent: Color32::from_rgb(0x1F, 0x6F, 0xEB),
            border: Color32::from_rgb(0xDF, 0xE6, 0xEE),
            separator: Color32::from_rgb(0xEC, 0xF1, 0xF7),
            stripe: Color32::from_rgb(0xFC, 0xFE, 0xFF),
            hover: Color32::from_rgb(0xF0, 0xF7, 0xFE),
            selected: Color32::from_rgb(0xD6, 0xE9, 0xFB),
            on_accent: Color32::WHITE,
            error: Color32::from_rgb(0xD9, 0x3A, 0x4E),
            success: Color32::from_rgb(0x00, 0xA8, 0x95),
            warn_bg: Color32::from_rgb(0xFF, 0xF4, 0xE0),
            warn_edge: Color32::from_rgb(0xF0, 0xD2, 0x9A),
            warn_ink: Color32::from_rgb(0x8A, 0x5A, 0x00),
            scrim: Color32::from_rgba_unmultiplied(7, 20, 36, 132),
        }
    }
}

/// 当前生效的表格行高（egui 点）。[`apply`] 未执行时回退默认 26 点。
pub fn row_height(ctx: &egui::Context) -> f32 {
    ctx.data(|data| {
        data.get_temp::<f32>(egui::Id::new(ROW_HEIGHT_KEY))
            .unwrap_or(26.0)
    })
}

/// 当前生效的表头 / 目录树行高（egui 点），比详情行高多 1 点。
pub fn tree_height(ctx: &egui::Context) -> f32 {
    ctx.data(|data| {
        data.get_temp::<f32>(egui::Id::new(TREE_HEIGHT_KEY))
            .unwrap_or(27.0)
    })
}

/// 图片查看器是否适应窗口（默认开：与历史行为一致的等比适配）。
pub fn viewer_fit(ctx: &egui::Context) -> bool {
    ctx.data(|data| {
        data.get_temp::<bool>(egui::Id::new(VIEWER_FIT_KEY))
            .unwrap_or(true)
    })
}

/// [`apply`] 记录的字号比例（14px 基准 = 1.0）。
pub fn font_scale(ctx: &egui::Context) -> f32 {
    ctx.data(|data| {
        data.get_temp::<f32>(egui::Id::new(FONT_SCALE_KEY))
            .unwrap_or(1.0)
    })
}

/// 目标 `pixels_per_point`＝原生缩放 × 字号比例。
///
/// 基准永远是**原生缩放**而不是当前值，所以重复调用 [`apply`] /
/// [`sync_scale`] 都不会把缩放累乘上去。注意 egui 0.33 的缩放请求要到
/// 下一次 `begin_pass` 才反映到 [`egui::Context::pixels_per_point`]：同一帧内
/// 读到的仍是旧值，判等时须考虑这一点（测试里先推进一帧再断言）。
fn target_pixels_per_point(ctx: &egui::Context, scale: f32) -> f32 {
    let native = ctx
        .input(|i| i.viewport().native_pixels_per_point)
        .unwrap_or(1.0);
    (native * scale).clamp(0.5, 4.0)
}

/// 每帧保险：eframe 会用系统缩放重设 `pixels_per_point`，若与目标值不符
/// （原生缩放 × 字号比例）则立即改回，字号设置因此在任何帧都生效。
/// 差值小于阈值时零开销；比例 1.0 时不做任何事。
/// 设置是绝对值，重复调用最高只多改一次（下一帧即相等），不会累乘。
pub fn sync_scale(ctx: &egui::Context) {
    let scale = font_scale(ctx);
    if (scale - 1.0).abs() < 0.01 {
        return;
    }
    let target = target_pixels_per_point(ctx, scale);
    if (ctx.pixels_per_point() - target).abs() > 0.01 {
        ctx.set_pixels_per_point(target);
        ctx.request_repaint();
    }
}

/// 把 `opt` 的主题、字号、行高、图片适应应用到 `ctx`。
///
/// App 启动后先调用一次，此后仅在用户应用设置时再调用。字号通过抬高
/// `pixels_per_point` 实现全局等比缩放，egui 控件与手绘布局（含 [`row_height`]
/// 等 egui 点值）一起跟随，无需逐处改 `FontId`。
pub fn apply(ctx: &egui::Context, opt: &Options) {
    let p = palette(opt.dark);

    // ── 全局 Visuals：内置控件（菜单、复选框、输入框、弹窗）随之换色 ──
    let mut v = if opt.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.widgets.inactive.bg_fill = p.panel;
    v.widgets.inactive.weak_bg_fill = p.panel;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.hovered.bg_fill = p.hover;
    v.widgets.hovered.weak_bg_fill = p.hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.active.bg_fill = p.selected;
    v.widgets.active.weak_bg_fill = p.selected;
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.open.bg_fill = p.panel;
    v.widgets.open.weak_bg_fill = p.panel;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, p.border);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, p.text);
    v.widgets.noninteractive.bg_fill = p.bg;
    v.widgets.noninteractive.weak_bg_fill = p.bg;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text_muted);
    v.selection.bg_fill = p.selected;
    v.selection.stroke = Stroke::new(1.0_f32, p.accent);
    v.hyperlink_color = p.accent;
    v.panel_fill = p.bg;
    v.window_fill = p.panel;
    v.window_stroke = Stroke::new(1.0_f32, p.border);
    v.faint_bg_color = p.surface;
    v.extreme_bg_color = if opt.dark {
        Color32::from_rgb(0x10, 0x14, 0x19)
    } else {
        Color32::from_rgb(0xF2, 0xF6, 0xFA)
    };
    v.error_fg_color = p.error;
    v.warn_fg_color = p.warn_ink;
    // 深色模式下统一压住继承的浅色文本，防止漏配的手绘文本看不清；
    // 个别需要自定义色的调用仍用 RichText::color 显式覆盖。
    v.override_text_color = if opt.dark { Some(p.text) } else { None };
    ctx.set_visuals(v);

    // ── 字号：抬高 pixels_per_point，整界面（文字 + 布局）等比缩放 ──
    let font_scale = (opt.font_size.max(1) as f32 / 14.0).clamp(0.5, 2.5);
    // 目标值以原生缩放为基准（见 `target_pixels_per_point`），先记录下来
    // 再写设置；egui 0.33 里新缩放从下一帧起才由 `pixels_per_point()` 返回。
    let target = target_pixels_per_point(ctx, font_scale);
    ctx.set_pixels_per_point(target);
    ctx.data_mut(|data| {
        data.insert_temp(egui::Id::new(FONT_SCALE_KEY), font_scale);
    });

    // ── 间距：随字号微调，控件不至于挤在一起 ────────────────────────
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 3.0 * font_scale);
        style.spacing.button_padding = egui::vec2(7.0, (3.0 * font_scale).clamp(2.0, 8.0));
        style.spacing.slider_width = (140.0 * font_scale).clamp(90.0, 420.0);
        style.spacing.scroll = ScrollStyle::solid();
    });

    // ── 行高与图片适应：供 browser / viewer 直接读取（单位与 FontId 一致） ──
    let row = (opt.row_height as f32).clamp(ROW_MIN, ROW_MAX);
    ctx.data_mut(|data| {
        data.insert_temp(egui::Id::new(ROW_HEIGHT_KEY), row);
        data.insert_temp(egui::Id::new(TREE_HEIGHT_KEY), row + HEADER_EXTRA);
        data.insert_temp(egui::Id::new(VIEWER_FIT_KEY), opt.viewer_fit);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(dark: bool, font_size: u32, row_height: u32, viewer_fit: bool) -> Options {
        Options {
            dark,
            font_size,
            row_height,
            viewer_fit,
            ..Options::default()
        }
    }

    /// 推进一帧。egui 0.33 里 `set_pixels_per_point` 只登记缩放请求，
    /// 新缩放要到下一次 `begin_pass` 才由 `pixels_per_point()` 返回，
    /// 所以测试断言前必须先跑一帧（模拟真实的一帧）。
    fn run_frame(ctx: &egui::Context) {
        let native = ctx.input(|i| i.viewport().native_pixels_per_point);
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        // 平台每帧都会带上原生缩放，这里照做，避免原生值丢失。
        raw.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                native_pixels_per_point: native,
                ..Default::default()
            },
        );
        let _ = ctx.run(raw, |_| {});
    }

    #[test]
    fn invert_is_self_inverse() {
        for (r, g, b) in [
            (0u8, 0u8, 0u8),
            (255, 255, 255),
            (0x1B, 0x2B, 0x3C),
            (0xD6, 0xE9, 0xFB),
        ] {
            let c = Color32::from_rgb(r, g, b);
            assert_eq!(invert(invert(c)), c);
        }
        assert_eq!(invert(Color32::WHITE), Color32::BLACK);
        // 深色正文色确实等于浅色正文色的等亮度反色。
        let pal = palette(true);
        assert_eq!(pal.text, invert(Color32::from_rgb(0x1B, 0x2B, 0x3C)));
    }

    #[test]
    fn ensure_contrast_fixes_unreadable_colors_only() {
        // 已达标：原样返回。
        let dark_ink = Color32::from_rgb(0x1B, 0x2B, 0x3C);
        assert_eq!(ensure_contrast(dark_ink, Color32::WHITE), dark_ink);
        // 白底白字 / 深底深字都被校正到 3:1 以上。
        let fixed = ensure_contrast(Color32::WHITE, Color32::WHITE);
        assert!(contrast_ratio(fixed, Color32::WHITE) >= MIN_CONTRAST);
        let bg = Color32::from_rgb(0x16, 0x1C, 0x23);
        let fixed = ensure_contrast(Color32::from_rgb(0x20, 0x28, 0x32), bg);
        assert!(contrast_ratio(fixed, bg) >= MIN_CONTRAST);
        // 深色模式提亮后色相关系不变（通道相对顺序保持）。
        assert!(fixed.r() < fixed.g() && fixed.g() < fixed.b() || fixed == Color32::WHITE);
    }

    #[test]
    fn palettes_keep_readable_contrast_in_both_modes() {
        for p in [palette(false), palette(true)] {
            for ink in [p.text, p.body, p.text_muted, p.accent, p.error] {
                assert!(
                    contrast_ratio(ink, p.bg) >= MIN_CONTRAST,
                    "ink {ink:?} vs bg {:?} = {:.2} (dark={})",
                    p.bg,
                    contrast_ratio(ink, p.bg),
                    p.dark
                );
            }
            assert!(contrast_ratio(p.text, p.selected) >= MIN_CONTRAST);
            assert!(contrast_ratio(p.text, p.hover) >= MIN_CONTRAST);
            assert!(contrast_ratio(p.on_accent, p.accent) >= MIN_CONTRAST);
            assert!(contrast_ratio(p.warn_ink, p.warn_bg) >= MIN_CONTRAST);
        }
        assert_ne!(palette(false).bg, palette(true).bg);
        // 中性层级排序不被反色打乱：浅色 亮底→暗纹，深色 暗底→亮纹。
        let (l, d) = (palette(false), palette(true));
        assert!(luminance(l.bg) > luminance(l.stripe));
        assert!(luminance(d.bg) < luminance(d.stripe));
        assert!(luminance(l.bg) > luminance(l.hover));
        assert!(luminance(d.bg) < luminance(d.hover));
    }

    #[test]
    fn palette_adapt_follows_mode() {
        let light = palette(false);
        let dark = palette(true);
        // 浅色模式原样；深色模式把只配了浅色的常量提亮到可读。
        let mid = Color32::from_rgb(0x8A, 0x5A, 0xD8);
        assert_eq!(light.adapt(mid), mid);
        let adapted = dark.adapt(mid);
        assert!(luminance(adapted) >= luminance(mid));
        assert!(contrast_ratio(adapted, dark.bg) >= MIN_CONTRAST);
        // 白底面板在深色模式下的替代值（亮度过低会被提起）。
        let picked = dark.adapt(Color32::from_rgb(0x20, 0x28, 0x32));
        assert!(contrast_ratio(picked, dark.bg) >= MIN_CONTRAST);
    }

    #[test]
    fn apply_sets_dark_visuals_and_stores_heights() {
        let ctx = egui::Context::default();
        apply(&ctx, &options(true, 18, 34, true));

        let v = ctx.style().visuals.clone();
        assert!(v.dark_mode);
        let p = palette(true);
        assert_eq!(v.panel_fill, p.bg);
        assert_eq!(v.window_fill, p.panel);
        assert_eq!(v.hyperlink_color, p.accent);
        assert_eq!(v.override_text_color, Some(p.text));
        assert_eq!(v.selection.bg_fill, p.selected);

        // 行高按设置值原样生效（点），树/表头多 1 点。
        assert_eq!(row_height(&ctx), 34.0);
        assert_eq!(tree_height(&ctx), 35.0);
        assert!(viewer_fit(&ctx));

        // 字号：pixels_per_point = 原生缩放 × 18/14。
        // egui 0.33 的缩放请求下一帧才生效，须先推进一帧再断言。
        let native = ctx
            .input(|i| i.viewport().native_pixels_per_point)
            .unwrap_or(1.0);
        run_frame(&ctx);
        assert!((ctx.pixels_per_point() - native * 18.0 / 14.0).abs() < 0.01);
        // 重复应用不累乘：目标始终按原生缩放算，仍是 18/14。
        apply(&ctx, &options(true, 18, 34, true));
        run_frame(&ctx);
        assert!((ctx.pixels_per_point() - native * 18.0 / 14.0).abs() < 0.01);
    }

    #[test]
    fn apply_light_mode_resets_defaults() {
        let ctx = egui::Context::default();
        apply(&ctx, &options(false, 14, 26, false));
        let v = ctx.style().visuals.clone();
        assert!(!v.dark_mode);
        assert_eq!(v.panel_fill, Color32::WHITE);
        assert_eq!(v.override_text_color, None);
        assert!(!viewer_fit(&ctx));
        assert_eq!(row_height(&ctx), 26.0);
    }

    #[test]
    fn sync_scale_restores_font_scaling_each_frame() {
        let ctx = egui::Context::default();
        // 默认比例 1.0：不做任何事。
        assert_eq!(font_scale(&ctx), 1.0);
        sync_scale(&ctx);

        apply(&ctx, &options(false, 21, 26, true));
        assert!((font_scale(&ctx) - 1.5).abs() < 0.01);
        let native = ctx
            .input(|i| i.viewport().native_pixels_per_point)
            .unwrap_or(1.0);
        run_frame(&ctx);
        assert!((ctx.pixels_per_point() - native * 1.5).abs() < 0.01);

        // 模拟平台每帧重设：先让缩放回落到 1.0，sync_scale 再改回 1.5 倍。
        ctx.set_pixels_per_point(native);
        run_frame(&ctx);
        assert!((ctx.pixels_per_point() - native).abs() < 0.01);
        sync_scale(&ctx);
        run_frame(&ctx);
        assert!((ctx.pixels_per_point() - native * 1.5).abs() < 0.01);
        // 再同步一次也不会继续放大（目标按原生缩放算，不累乘）。
        sync_scale(&ctx);
        run_frame(&ctx);
        assert!((ctx.pixels_per_point() - native * 1.5).abs() < 0.01);
    }

    #[test]
    fn heights_fall_back_before_apply_and_clamp_after() {
        let ctx = egui::Context::default();
        // 未调用 apply：回退到首批默认（行 26、树 27、适应开）。
        assert_eq!(row_height(&ctx), 26.0);
        assert_eq!(tree_height(&ctx), 27.0);
        assert!(viewer_fit(&ctx));

        // 极端值不 panic、不产生 NaN：按最小 / 最大档收敛。
        apply(&ctx, &options(true, 0, 0, true));
        assert!(ctx.pixels_per_point().is_finite());
        assert_eq!(row_height(&ctx), ROW_MIN);
        apply(&ctx, &options(false, u32::MAX, u32::MAX, false));
        assert!(ctx.pixels_per_point() <= 4.0);
        assert_eq!(row_height(&ctx), ROW_MAX);
    }
}
