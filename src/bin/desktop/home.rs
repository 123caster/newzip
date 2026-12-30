#[path = "landing.rs"]
mod landing;
use super::*;
use egui::{Align2, FontId, Painter, Rect, Shape, pos2, vec2};

/// 左侧只有两个页面：压缩与解压。原来的「自解压 / 转换」页已并入解压页顶部的
/// 操作栏（`制作自解压包` 走原有 `sfx` 动作），不再单独成页。
#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
enum Page {
    Pack,
    #[default]
    Extract,
}

#[derive(Default)]
pub(super) struct Home {
    page: Page,
}

/// 首页写明的实际压缩格式：与 `options.format` 同一编码
/// （0 ZIP / 1 7Z / 2 TAR / 3 GZIP / 4 BZIP2 / 5 XZ）；未知编码回退 ZIP。
pub(super) fn format_label(format: u32) -> &'static str {
    match format {
        1 => "7Z",
        2 => "TAR",
        3 => "GZIP",
        4 => "BZIP2",
        5 => "XZ",
        _ => "ZIP",
    }
}

/// 首页压缩页的实际格式说明：明确写清默认格式，避免用户以为永远是 ZIP。
pub(super) fn pack_hint(format: u32) -> String {
    let label = format_label(format);
    format!("选择文件或文件夹，按设置创建 {label} 压缩包")
}

/// 解压页文件列表上方操作栏的高度（紧凑，不遮挡列表）。
const EXTRACT_BAR_H: f32 = 36.0;

/// 侧栏入口卡片尺寸与组内间距。
const SIDEBAR_CARD: Vec2 = Vec2::new(104.0, 92.0);
const SIDEBAR_GAP: f32 = 12.0;

/// 侧栏两个入口卡片的位置：整组在侧栏里垂直居中，图标在上、文字在下。
fn sidebar_cards(r: Rect) -> [Rect; 2] {
    let top = r.center().y - (SIDEBAR_CARD.y * 2.0 + SIDEBAR_GAP) * 0.5;
    [
        Rect::from_center_size(pos2(r.center().x, top + SIDEBAR_CARD.y * 0.5), SIDEBAR_CARD),
        Rect::from_center_size(
            pos2(r.center().x, top + SIDEBAR_CARD.y * 1.5 + SIDEBAR_GAP),
            SIDEBAR_CARD,
        ),
    ]
}

/// 侧栏图标：0 = 解压（箭头向上取出），1 = 压缩（箭头向下压入）。
/// `scale` 同时放大线条与尺寸，侧栏用大号图标。
fn icon(p: &Painter, c: egui::Pos2, kind: usize, color: Color32, scale: f32) {
    let s = Stroke::new(1.35_f32 * scale, color);
    let at = |x, y| c + vec2(x, y) * scale;
    // 箱体。
    p.rect_stroke(
        Rect::from_min_max(at(-10., -7.), at(9., 8.)),
        2,
        s,
        StrokeKind::Middle,
    );
    p.line(
        vec![at(-10., -6.), at(-10., -10.), at(-2., -10.), at(1., -7.)],
        s,
    );
    // 方向箭头。
    let d = if kind == 0 { -1. } else { 1. };
    p.line_segment([at(0., -4. * d), at(0., 5. * d)], s);
    p.line(vec![at(-4., d), at(0., 5. * d), at(4., d)], s);
}

fn document(p: &Painter, c: egui::Pos2, page: Color32) {
    let at = |x, y| c + vec2(x, y);
    // 插图底色跟随主题：浅色沿用原来的浅蓝纸，暗色改成深灰蓝，避免白纸刺眼。
    let dark = theme::luminance(page) < 0.35;
    let paper = if dark {
        Color32::from_rgb(58, 72, 92)
    } else {
        Color32::from_rgb(207, 222, 244)
    };
    p.rect_filled(Rect::from_min_max(at(-42., -47.), at(10., 46.)), 5, paper);
    p.add(Shape::convex_polygon(
        vec![at(8., -47.), at(42., -17.), at(42., 42.), at(8., 42.)],
        paper,
        Stroke::NONE,
    ));
    p.rect_filled(
        Rect::from_min_max(at(-38., -18.), at(42., 47.)),
        5,
        if dark {
            Color32::from_rgb(46, 92, 160)
        } else {
            Color32::from_rgb(73, 135, 230)
        },
    );
    p.add(Shape::convex_polygon(
        vec![at(9., -47.), at(42., -18.), at(13., -18.), at(9., -22.)],
        if dark {
            Color32::from_rgb(34, 68, 122)
        } else {
            Color32::from_rgb(41, 100, 191)
        },
        Stroke::NONE,
    ));
    for (y, a) in [(-4., 224), (7., 154), (18., 80)] {
        p.rect_filled(
            Rect::from_min_max(at(-23., y), at(20., y + 4.5)),
            3,
            Color32::from_white_alpha(a),
        );
    }
}

impl App {
    /// 左侧只保留「压缩」与「解压」两项，整组垂直居中：大图标在上、文字在下，
    /// 选中是浅蓝圆角卡片，悬停有更浅的反馈。顶部菜单、设置与旧的自解压页已删除。
    pub(super) fn sidebar(&mut self, ui: &mut egui::Ui) {
        // 侧栏配色跟随主题：选中为浅蓝、悬停更浅，暗色下取调色板同名槽位，
        // 因此深色模式不会出现白底深字或亮线。
        let skin = Skin::current(ui.ctx());
        let pal = theme::Palette::current(ui.ctx());
        let r = ui.max_rect();
        let p = ui.painter();
        // 浅色沿用原来的浅灰竖线，暗色取主题分隔线，避免暗底上留一条亮线。
        let edge = if pal.dark {
            skin.hairline
        } else {
            Color32::from_gray(241)
        };
        p.vline(r.right(), r.y_range(), Stroke::new(1_f32, edge));

        // （文字，页面，图标）：压缩用向下的箭头，解压用向上的箭头。
        let entries = [
            ("压缩", Page::Pack, 1usize),
            ("解压", Page::Extract, 0usize),
        ];
        let cards = sidebar_cards(r);
        for (i, (label, page, kind)) in entries.iter().enumerate() {
            let b = cards[i];
            let response = ui
                .interact(b, ui.id().with(i), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let active = self.home.page == *page;
            // 选中用浅蓝圆角卡片，悬停更浅；默认透明，保持简洁不抢视觉。
            if active {
                p.rect_filled(b, 12, pal.selected);
            } else if response.hovered() {
                p.rect_filled(b, 12, pal.hover);
            }
            let ink = if active { skin.accent } else { skin.muted };
            icon(p, b.center() - vec2(0., 12.), *kind, ink, 1.9);
            p.text(
                b.center() + vec2(0., 26.),
                Align2::CENTER_CENTER,
                *label,
                FontId::proportional(16.),
                ink,
            );
            if response.clicked() {
                self.home.page = *page;
            }
        }
        art::logo(p, pos2(r.center().x, r.bottom() - 42.));
    }

    /// 解压列表上方的紧凑操作栏：左侧依次是「全部解压」「打开其他包」
    /// 「制作自解压包」，右侧显示当前包名与始终可见的「×」（关闭当前压缩包）。
    ///
    /// 窄窗口下按钮逐级缩小字号、包名截断，各控件互不遮挡；「×」永远贴在最右，
    /// 因此关闭入口不会因为窗口变窄而消失。
    fn extract_bar(&mut self, ui: &mut egui::Ui, bar: Rect, path: &Path) -> Option<String> {
        let skin = Skin::current(ui.ctx());
        let pal = theme::Palette::current(ui.ctx());
        let mut action = None;

        ui.painter()
            .rect_filled(bar, egui::CornerRadius::ZERO, pal.panel);
        ui.painter().hline(
            bar.x_range(),
            bar.bottom() - 0.5,
            Stroke::new(1_f32, skin.hairline),
        );

        let button_h = 26.0_f32;
        let top = bar.center().y - button_h * 0.5;
        let left = bar.left() + 10.0;
        // 「×」始终可见：先给它留出位置，其余宽度分给按钮与包名。
        let close_w = 26.0_f32;
        let close_rect = Rect::from_min_size(
            pos2(bar.right() - 8.0 - close_w, top),
            vec2(close_w, button_h),
        );
        let avail = close_rect.left() - 8.0 - left;

        // 左侧三个动作：宽度不够时逐级缩小字号，保证不与「×」相撞。
        let labels = [
            ("全部解压", "extract_all", true),
            ("打开其他包", "open", false),
            ("制作自解压包", "sfx", false),
        ];
        let width_of = |label: &str, font: f32| label.chars().count() as f32 * font + 22.0;
        let mut font = 13.0_f32;
        let mut widths = [0.0_f32; 3];
        loop {
            for (i, (label, _, _)) in labels.iter().enumerate() {
                widths[i] = width_of(label, font);
            }
            let total: f32 = widths.iter().sum::<f32>() + 8.0 * (labels.len() as f32 - 1.0);
            if total <= avail || font <= 10.0 {
                break;
            }
            font -= 1.0;
        }

        let mut x = left;
        for (i, (label, cmd, primary)) in labels.iter().enumerate() {
            let rect = Rect::from_min_size(pos2(x, top), vec2(widths[i], button_h));
            let button = egui::Button::new(RichText::new(*label).size(font).color(if *primary {
                skin.on_accent
            } else {
                skin.accent
            }))
            .fill(if *primary { skin.accent } else { skin.card })
            .stroke(Stroke::new(
                1_f32,
                if *primary { skin.accent } else { skin.hairline },
            ))
            .corner_radius(6);
            if ui.put(rect, button).clicked() {
                action = Some((*cmd).to_owned());
            }
            x += widths[i] + 8.0;
        }

        // 余宽显示当前包名：单行右对齐并截断，绝不挤占按钮或「×」。
        let name_left = x;
        let name_right = close_rect.left() - 8.0;
        if name_right - name_left > 24.0 {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            let full = path.to_string_lossy().into_owned();
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(Rect::from_min_max(
                        pos2(name_left, bar.top()),
                        pos2(name_right, bar.bottom()),
                    ))
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
                |ui| {
                    let _ = ui
                        .add(
                            egui::Label::new(RichText::new(name).size(13.0).color(skin.muted))
                                .truncate(),
                        )
                        .on_hover_text(full);
                },
            );
        }

        // 关闭当前压缩包：始终可见，悬停给出说明，交给主程序处理 `close`。
        let close = egui::Button::new(RichText::new("×").size(15.0).color(skin.muted))
            .fill(skin.card)
            .stroke(Stroke::new(1_f32, skin.hairline))
            .corner_radius(6);
        if ui
            .put(close_rect, close)
            .on_hover_text("关闭当前压缩包")
            .clicked()
        {
            action = Some("close".to_owned());
        }
        action
    }

    pub(super) fn workspace(&mut self, ui: &mut egui::Ui) -> Option<String> {
        // 浏览器直接使用整块工作区。进度窗浮在其上，打开或收起时不改变目录列宽。
        if self.home.page == Page::Extract
            && let Some(path) = self.archive.clone()
        {
            // 文件列表上方一条紧凑操作栏：左侧「全部解压」「打开其他包」
            // 「制作自解压包」，右侧当前包名与「×」。不遮挡列表，侧栏隐藏时同样可用。
            let full = ui.max_rect();
            let bar = Rect::from_min_size(full.min, vec2(full.width(), EXTRACT_BAR_H));
            let action = self.extract_bar(ui, bar, &path);
            let rest = Rect::from_min_max(pos2(full.left(), bar.bottom()), full.max);
            // 显式分别借用浏览器与条目列表，避免闭包整体借用 `self`。
            let (browser, files) = (&mut self.browser, &self.files);
            ui.scope_builder(egui::UiBuilder::new().max_rect(rest), |ui| {
                browser.show(ui, &path, files);
            });
            return action;
        }
        // 首页必须写明实际压缩格式：这里取设置中心的默认格式，不再固定写 ZIP。
        let format = self.options.format;
        // 首页文字与按钮同样跟随主题：暗色下标题、说明与次要按钮都保持可读；
        // 浅色沿用历史常量，逐像素不变。
        let skin = Skin::current(ui.ctx());
        let dark = theme::Palette::current(ui.ctx()).dark;
        let title_ink = if dark {
            skin.ink
        } else {
            Color32::from_gray(24)
        };
        let hint_ink = if dark {
            skin.muted
        } else {
            Color32::from_gray(108)
        };
        let primary_fill = if dark {
            skin.accent
        } else {
            Color32::from_rgb(48, 120, 226)
        };
        let on_primary = if dark { skin.on_accent } else { WHITE };
        let r = ui.max_rect();
        let c = r.center() - vec2(0., 112.);
        let pack_text = pack_hint(format);
        let (title, hint, button, key) = match self.home.page {
            Page::Pack => (
                "压缩文件",
                pack_text.as_str(),
                "添加文件或文件夹",
                "pack_mixed",
            ),
            Page::Extract => (
                "拖放文件到这里",
                "支持 ZIP / 7Z / RAR / TAR / GZ / BZ2 / ISO",
                "打开压缩包",
                "open",
            ),
        };
        // 首页插图也用主题中的文档色，避免暗色下留一块亮纸。
        document(ui.painter(), c, skin.page);
        ui.painter().text(
            c + vec2(0., 96.),
            Align2::CENTER_CENTER,
            title,
            FontId::proportional(28.),
            title_ink,
        );
        ui.painter().text(
            c + vec2(0., 133.),
            Align2::CENTER_CENTER,
            hint,
            FontId::proportional(15.),
            hint_ink,
        );
        let center = c + vec2(0., 192.);
        // 无论是否已打开压缩包，首页只有一个居中的主按钮：压缩页为「添加文件或文件夹」
        // （`pack_mixed`，文件与文件夹一起选），解压页为「打开压缩包」。
        let b = Rect::from_center_size(center, vec2(186., 40.));
        let btn = egui::Button::new(RichText::new(button).size(16.).color(on_primary))
            .corner_radius(8)
            .stroke(Stroke::new(1_f32, primary_fill))
            .fill(primary_fill);
        let mut action = None;
        if ui
            .put(b, btn)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            action = Some(key.into());
        }
        action
    }
}
impl Home {
    /// 打开压缩包后固定停在解压页。
    pub(super) fn loaded(&mut self) {
        self.page = Page::Extract;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 跑一帧并收集所有文字及其左上角坐标（按 `render` 的真实界面绘制）。
    fn frame_texts(
        ctx: &egui::Context,
        app: &mut App,
        size: Vec2,
        pos: Option<egui::Pos2>,
        press: Option<bool>,
    ) -> Vec<(String, egui::Pos2)> {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        if let Some(pos) = pos {
            raw.events.push(egui::Event::PointerMoved(pos));
            if let Some(pressed) = press {
                raw.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        let output = ctx.run(raw, |ctx| app.render(ctx));
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::epaint::Shape::Text(text) => Some((text.galley.text().to_owned(), text.pos)),
                _ => None,
            })
            .collect()
    }

    /// 真实 ZIP：只含一个 `中文.txt`。
    fn zip_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("中文.txt");
        std::fs::write(&input, "你好 NewZip").unwrap();
        let archive = dir.path().join("示例压缩包.zip");
        newzip::create(&archive, &input).unwrap();
        (dir, archive)
    }

    fn wait_loaded(ctx: &egui::Context, app: &mut App) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.busy && std::time::Instant::now() < deadline {
            app.poll(ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// 直接跑一帧工作区（不经主程序派发），返回画出的文字与工作区给出的动作。
    ///
    /// 用它验证动作名（如 `close` / `sfx`），避免测试真的弹出系统对话框。
    fn workspace_frame(
        ctx: &egui::Context,
        app: &mut App,
        size: Vec2,
        pos: Option<egui::Pos2>,
        press: Option<bool>,
    ) -> (Vec<(String, egui::Pos2)>, Option<String>) {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        if let Some(pos) = pos {
            raw.events.push(egui::Event::PointerMoved(pos));
            if let Some(pressed) = press {
                raw.events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        let action = std::cell::RefCell::new(None);
        let output = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                *action.borrow_mut() = app.home_view(ui);
            });
        });
        let texts = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::epaint::Shape::Text(text) => Some((text.galley.text().to_owned(), text.pos)),
                _ => None,
            })
            .collect();
        (texts, action.into_inner())
    }

    /// 真实 ZIP：只含一个 `中文.txt`。
    fn find_text(texts: &[(String, egui::Pos2)], label: &str) -> egui::Pos2 {
        texts
            .iter()
            .find(|(text, _)| text == label)
            .map(|(_, pos)| *pos)
            .unwrap_or_else(|| panic!("缺少「{label}」：{texts:?}"))
    }

    /// 首页必须写明实际压缩格式：默认 ZIP，改了设置就显示真实格式。
    #[test]
    fn pack_hint_names_the_actual_format() {
        assert_eq!(format_label(0), "ZIP");
        assert_eq!(format_label(1), "7Z");
        assert_eq!(format_label(2), "TAR");
        assert_eq!(format_label(3), "GZIP");
        assert_eq!(format_label(4), "BZIP2");
        assert_eq!(format_label(5), "XZ");
        assert_eq!(format_label(99), "ZIP", "未知编码回退 ZIP");
        assert!(pack_hint(0).contains("ZIP"));
        assert!(pack_hint(1).contains("7Z"));
        assert!(!pack_hint(1).contains("ZIP 压缩包"), "不能一律写 ZIP");
    }

    /// 侧栏只剩「压缩」「解压」两项，并且整组垂直居中。
    #[test]
    fn sidebar_has_only_two_centered_entries() {
        let r = Rect::from_min_size(pos2(0., 0.), vec2(128., 600.));
        let cards = sidebar_cards(r);
        // 整组中心与侧栏中心一致：上下两项对称分布。
        let mid = (cards[0].center().y + cards[1].center().y) * 0.5;
        assert!(
            (mid - r.center().y).abs() < 0.01,
            "两个入口作为一组垂直居中：{mid} vs {}",
            r.center().y
        );
        assert!(cards[0].center().y < r.center().y);
        assert!(cards[1].center().y > r.center().y);
        // 两张卡片不重叠，且都在侧栏内。
        assert!(!cards[0].intersects(cards[1]));
        for card in cards {
            assert!(r.contains_rect(card));
        }
    }

    #[test]
    fn landing_keeps_both_actions_centered_until_input_is_selected() {
        for sidebar in [true, false] {
            let mut app = App::headless();
            app.options.show_sidebar = sidebar;
            let ctx = egui::Context::default();
            let size = vec2(800., 540.);
            for (label, cmd) in [("压缩", "pack_mixed"), ("解压", "open")] {
                let (texts, _) = workspace_frame(&ctx, &mut app, size, None, None);
                for stale in ["选文件", "选文件夹", "打开压缩包"] {
                    assert!(
                        !texts.iter().any(|(t, _)| t == stale),
                        "旧按钮「{stale}」不应存在：{texts:?}"
                    );
                }
                let left = find_text(&texts, "压缩");
                let right = find_text(&texts, "解压");
                assert!(left.x > 128. && left.x < size.x / 2. && right.x > size.x / 2.);
                let point = find_text(&texts, label) + vec2(5., 5.);
                let mut clicked = None;
                for pressed in [None, Some(true), Some(false)] {
                    let (_, action) = workspace_frame(&ctx, &mut app, size, Some(point), pressed);
                    clicked = action.or(clicked);
                }
                assert_eq!(clicked.as_deref(), Some(cmd), "{label}");
            }
        }
    }

    #[test]
    fn folder_selection_moves_to_rail_and_cancellation_returns_home() {
        let ctx = egui::Context::default();
        let mut app = App::headless();
        let size = vec2(900., 600.);
        let position =
            |app: &mut App| find_text(&workspace_frame(&ctx, app, size, None, None).0, "压缩").x;
        let start = position(&mut app);
        let dir = tempfile::tempdir().unwrap();
        app.pack_with_defaults(&ctx, vec![dir.path().to_owned()])
            .unwrap();
        for _ in 0..5 {
            position(&mut app);
        }
        let middle = position(&mut app);
        for _ in 0..24 {
            position(&mut app);
        }
        let end = position(&mut app);
        assert_eq!(app.home.page, Page::Pack);
        assert!(
            start > middle && middle > end && end < 128.,
            "{start} {middle} {end}"
        );
        app.jobs = Default::default();
        for _ in 0..24 {
            position(&mut app);
        }
        assert_eq!(position(&mut app), start);
    }

    /// 侧栏绘制时只有「压缩」「解压」两项文字。
    #[test]
    fn sidebar_shows_only_pack_and_extract() {
        let mut app = App::headless();
        let ctx = egui::Context::default();
        let size = vec2(900., 600.);
        let (_dir, archive) = zip_fixture();
        app.load(archive, &ctx);
        wait_loaded(&ctx, &mut app);
        let texts = frame_texts(&ctx, &mut app, size, None, None);
        assert!(
            texts.iter().any(|(text, _)| text == "压缩"),
            "侧栏要有「压缩」：{texts:?}"
        );
        assert!(
            texts.iter().any(|(text, _)| text == "解压"),
            "侧栏要有「解压」：{texts:?}"
        );
        let rail: Vec<_> = texts
            .iter()
            .filter(|(_, pos)| pos.x < 128. && pos.y >= chrome::MENU_H && pos.y < size.y - STATUS_H)
            .map(|(text, _)| text.as_str())
            .collect();
        assert_eq!(rail, ["压缩", "解压"]);
        let settings = find_text(&texts, "设置");
        assert!(settings.x > size.x - 80. && settings.y < chrome::MENU_H);
        assert!(find_text(&texts, "文件(F)").y < chrome::MENU_H);
    }

    /// 点侧栏可切换压缩页与解压页。
    #[test]
    fn sidebar_switches_between_pack_and_extract() {
        for size in [vec2(800., 540.), vec2(1220., 850.)] {
            let mut app = App::headless();
            let ctx = egui::Context::default();
            let (_dir, archive) = zip_fixture();
            app.load(archive, &ctx);
            wait_loaded(&ctx, &mut app);
            let click = |app: &mut App, y| {
                let pos = pos2(64., y);
                for pressed in [None, Some(true), Some(false)] {
                    let mut input = egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                        ..Default::default()
                    };
                    input.events.push(egui::Event::PointerMoved(pos));
                    if let Some(pressed) = pressed {
                        input.events.push(egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                    let _ = ctx.run(input, |ctx| app.render(ctx));
                }
            };
            assert_eq!(app.home.page, Page::Extract);
            let cards = sidebar_cards(Rect::from_min_size(pos2(0., 0.), vec2(128., size.y)));
            click(&mut app, cards[0].center().y);
            assert_eq!(app.home.page, Page::Pack);
            click(&mut app, cards[1].center().y);
            assert_eq!(app.home.page, Page::Extract);
        }
    }

    /// 解压页：操作栏在文件列表上方，左侧三个动作、右侧包名与「×」。
    #[test]
    fn extract_page_puts_actions_in_a_compact_top_bar() {
        let (_dir, archive) = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        app.load(archive.clone(), &ctx);
        wait_loaded(&ctx, &mut app);
        assert!(app.archive.is_some(), "{}", app.status);

        let size = vec2(900., 600.);
        let texts = frame_texts(&ctx, &mut app, size, None, None);
        let all = find_text(&texts, "全部解压");
        let open = find_text(&texts, "打开其他包");
        let sfx = find_text(&texts, "制作自解压包");
        let close = find_text(&texts, "×");
        // 操作栏在顶部一行内，且自左向右依次排列。
        assert!(
            all.y < 120.0 && open.y < 120.0 && sfx.y < 120.0,
            "{all:?} {open:?} {sfx:?}"
        );
        assert!((all.y - open.y).abs() < 4.0, "三个按钮在同一行");
        assert!(
            all.x < open.x && open.x < sfx.x,
            "按钮顺序：全部解压、打开其他包、制作自解压包"
        );
        assert!(sfx.x < close.x, "「×」在最右侧");
        assert!(
            texts
                .iter()
                .any(|(text, _)| text.contains("示例压缩包.zip")),
            "右侧要显示当前包名：{texts:?}"
        );

        // 点「全部解压」：登记整包解压草稿。
        let target = all + vec2(6.0, 6.0);
        for pressed in [None, Some(true), Some(false)] {
            let _ = frame_texts(&ctx, &mut app, size, Some(target), pressed);
        }
        assert_eq!(
            app.jobs.draft_extract_archives(),
            Some(vec![archive.clone()]),
            "「全部解压」必须登记整包解压"
        );
    }

    /// 窄窗口：三个按钮、文件名与「×」互不遮挡，「×」仍在最右可见。
    #[test]
    fn narrow_window_keeps_bar_controls_apart() {
        let (_dir, archive) = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        app.load(archive.clone(), &ctx);
        wait_loaded(&ctx, &mut app);

        let size = vec2(520., 420.);
        let texts = frame_texts(&ctx, &mut app, size, None, None);
        let all = find_text(&texts, "全部解压");
        let open = find_text(&texts, "打开其他包");
        let sfx = find_text(&texts, "制作自解压包");
        let close = find_text(&texts, "×");
        assert!(all.x < open.x && open.x < sfx.x, "按钮仍按顺序排列");
        assert!(sfx.x < close.x, "「×」始终在按钮右侧");
        assert!(close.x < size.x, "「×」没有溢出窗口");
        // 包名被截断，不会压住「×」。
        let name = texts
            .iter()
            .find(|(text, _)| text.contains("示例压缩包"))
            .map(|(_, pos)| *pos);
        if let Some(name) = name {
            assert!(name.x < close.x, "包名不能压住「×」：{name:?} {close:?}");
        }
    }

    /// 从主窗口点击关闭后回到空白解压页，不留下压缩包信息。
    #[test]
    fn close_button_clears_archive_and_status_bar() {
        let (_dir, archive) = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        app.load(archive.clone(), &ctx);
        wait_loaded(&ctx, &mut app);
        assert!(app.archive.is_some(), "{}", app.status);

        let size = vec2(900., 600.);
        let texts = frame_texts(&ctx, &mut app, size, None, None);
        let counts = app.status_counts();
        assert!(!counts.is_empty());
        assert!(texts.iter().any(|(t, _)| t == &counts));
        let target = find_text(&texts, "×") + vec2(5.0, 5.0);
        for pressed in [None, Some(true), Some(false)] {
            frame_texts(&ctx, &mut app, size, Some(target), pressed);
        }
        for _ in 0..24 {
            frame_texts(&ctx, &mut app, size, None, None);
        }
        let texts = frame_texts(&ctx, &mut app, size, None, None);
        assert!(app.archive.is_none() && archive.is_file());
        assert!(texts.iter().any(|(t, _)| t == "压缩"));
        assert!(texts.iter().any(|(t, _)| t == "解压"));
        assert!(!texts.iter().any(|(t, _)| t == "打开压缩包"));
        assert!(!texts.iter().any(|(t, _)| t == &counts
            || t.contains("示例压缩包")
            || t == "×"
            || t == "全部解压"
            || t == "就绪"
            || t.contains("个文件夹")));
    }

    /// 「制作自解压包」走原有 `sfx` 动作。
    #[test]
    fn sfx_button_routes_to_sfx_action() {
        let (_dir, archive) = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        app.load(archive.clone(), &ctx);
        wait_loaded(&ctx, &mut app);
        assert!(app.archive.is_some(), "{}", app.status);

        let size = vec2(900., 600.);
        let (texts, _) = workspace_frame(&ctx, &mut app, size, None, None);
        let target = find_text(&texts, "制作自解压包") + vec2(6.0, 6.0);
        let mut action = None;
        for pressed in [None, Some(true), Some(false)] {
            let (_, next) = workspace_frame(&ctx, &mut app, size, Some(target), pressed);
            if next.is_some() {
                action = next;
            }
        }
        assert_eq!(action.as_deref(), Some("sfx"), "「制作自解压包」必须走 sfx");
    }

    /// 侧栏隐藏时操作栏仍然可用（不依赖侧栏按钮）。
    #[test]
    fn extract_bar_works_without_sidebar() {
        let (_dir, archive) = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        app.options.show_sidebar = false;
        app.load(archive.clone(), &ctx);
        wait_loaded(&ctx, &mut app);
        assert!(app.archive.is_some(), "{}", app.status);

        let size = vec2(900., 600.);
        let texts = frame_texts(&ctx, &mut app, size, None, None);
        let all = find_text(&texts, "全部解压");
        assert!(all.x < 40.0, "工作区从最左侧开始：{all:?}");

        let target = all + vec2(6.0, 6.0);
        for pressed in [None, Some(true), Some(false)] {
            let _ = frame_texts(&ctx, &mut app, size, Some(target), pressed);
        }
        assert_eq!(
            app.jobs.draft_extract_archives(),
            Some(vec![archive]),
            "无侧栏时点「全部解压」同样生效"
        );
    }

    /// 打开压缩包再切到压缩页：只有唯一主按钮「添加文件或文件夹」，点击返回
    /// `pack_mixed`；用 `workspace_frame` 捕获命令，绝不让测试真的弹系统窗口。
    #[test]
    fn loaded_archive_pack_page_has_only_the_mixed_add_button() {
        let (_dir, archive) = zip_fixture();
        let ctx = egui::Context::default();
        let mut app = App::headless();
        app.load(archive, &ctx);
        wait_loaded(&ctx, &mut app);
        assert!(app.archive.is_some(), "{}", app.status);

        // 打开压缩包后固定停在解压页；先切到压缩页。
        assert_eq!(app.home.page, Page::Extract);
        app.home.page = Page::Pack;

        let size = vec2(900., 600.);
        let (texts, _) = workspace_frame(&ctx, &mut app, size, None, None);
        let add = find_text(&texts, "添加文件或文件夹");
        // 旧的双按钮与解压页主按钮都不得再出现。
        for stale in ["选择文件", "选择文件夹", "打开压缩包"] {
            assert!(
                !texts.iter().any(|(text, _)| text == stale),
                "已打开压缩包的压缩页不得出现「{stale}」：{texts:?}"
            );
        }
        // 唯一主按钮：工作区水平居中。
        assert!(
            (add.x - (size.x * 0.5)).abs() < 60.,
            "主按钮应居中：{add:?} 宽 900"
        );

        // 点击主按钮：只返回 pack_mixed 命令，不打开任何系统弹窗。
        let target = add + vec2(6.0, 6.0);
        let mut action = None;
        for pressed in [None, Some(true), Some(false)] {
            let (_, next) = workspace_frame(&ctx, &mut app, size, Some(target), pressed);
            if next.is_some() {
                action = next;
            }
        }
        assert_eq!(
            action.as_deref(),
            Some("pack_mixed"),
            "主按钮必须走首页一致的 pack_mixed 命令"
        );
    }
}
