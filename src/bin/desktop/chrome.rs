//! 经典 Windows 风格顶部菜单与蓝色工具栏。
//!
//! 本模块只负责显示与动作名称，不执行任何业务，也不处理快捷键。

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Layout, Pos2, Rect, RichText, Sense,
    Stroke, StrokeKind, Ui, UiBuilder, vec2,
};

const MENU_H: f32 = 26.0;
const SMALL_BAR_H: f32 = 58.0;
const LARGE_BAR_H: f32 = 88.0;

const WHITE: Color32 = Color32::WHITE;
const INK: Color32 = Color32::from_rgb(0x1C, 0x1C, 0x1C);
const MUTED: Color32 = Color32::from_rgb(0x70, 0x78, 0x80);
const DISABLED_INK: Color32 = Color32::from_rgb(0xA7, 0xAD, 0xB3);
const MENU_HOVER: Color32 = Color32::from_rgb(0xDC, 0xEC, 0xFA);
const MENU_ACTIVE: Color32 = Color32::from_rgb(0xC7, 0xE1, 0xF7);
const SEPARATOR: Color32 = Color32::from_rgb(0xD9, 0xDF, 0xE5);
const TOP_BLUE: Color32 = Color32::from_rgb(0x51, 0xA6, 0xE6);
const BOTTOM_BLUE: Color32 = Color32::from_rgb(0x03, 0x75, 0xCF);
const EDGE_BLUE: Color32 = Color32::from_rgb(0x2B, 0x83, 0xC7);

const CODEPAGES: [(&str, u32); 15] = [
    ("默认", 0),
    ("UTF-8", 65001),
    ("简体中文 GBK", 936),
    ("繁体中文 Big5", 950),
    ("日语 Shift-JIS", 932),
    ("韩语", 949),
    ("中欧", 1250),
    ("西里尔", 1251),
    ("西欧", 1252),
    ("希腊", 1253),
    ("土耳其", 1254),
    ("希伯来", 1255),
    ("阿拉伯", 1256),
    ("波罗的海", 1257),
    ("泰语", 874),
];

pub(crate) struct State<'a> {
    pub loaded: bool,
    pub writable: bool,
    pub selected: bool,
    /// 应用当前可交互（未忙碌）。
    pub enabled: bool,
    pub recent: &'a [std::path::PathBuf],
    /// 0 隐藏、1 小图标、2 大图标。
    pub toolbar: u8,
    pub topmost: bool,
    pub status: bool,
    pub codepage: u32,
}

/// 绘制整块顶栏。调用方须提供足额 `max_rect`，宽度会铺满。
pub(crate) fn show(ui: &mut egui::Ui, state: State<'_>) -> Option<String> {
    let full = ui.max_rect();
    let bar_h = match state.toolbar {
        0 => 0.0,
        1 => SMALL_BAR_H,
        _ => LARGE_BAR_H,
    };
    let body_h = MENU_H + bar_h;
    let body = Rect::from_min_size(full.min, vec2(full.width(), body_h));

    ui.painter().rect_filled(body, CornerRadius::same(0), WHITE);

    let mut action = None;
    let menu_rect = Rect::from_min_size(body.min, vec2(body.width(), MENU_H));
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(menu_rect)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            top_style(ui);
            ui.add_space(5.0);
            let _ = egui::MenuBar::new().ui(ui, |ui| {
                let _ = ui.menu_button(top_label("文件(F)"), |ui| {
                    file_body(ui, &state, &mut action);
                });
                let _ = ui.menu_button(top_label("编辑(E)"), |ui| {
                    edit_body(ui, &state, &mut action);
                });
                let _ = ui.menu_button(top_label("查找(I)"), |ui| {
                    find_body(ui, &state, &mut action);
                });
                let _ = ui.menu_button(top_label("选项(O)"), |ui| {
                    options_body(ui, &state, &mut action);
                });
                let _ = ui.menu_button(top_label("视图(V)"), |ui| {
                    view_body(ui, &state, &mut action);
                });
                let _ = ui.menu_button(top_label("帮助(H)"), |ui| {
                    help_body(ui, &state, &mut action);
                });
            });
        },
    );

    if bar_h > 0.0 {
        let toolbar_rect =
            Rect::from_min_max(egui::pos2(body.left(), menu_rect.bottom()), body.max);
        paint_gradient(ui.painter(), toolbar_rect);
        toolbar(ui, toolbar_rect, &state, &mut action);
    }

    action
}

fn top_label(text: &str) -> RichText {
    RichText::new(text).size(15.0).color(INK)
}

fn top_style(ui: &mut Ui) {
    let v = ui.visuals_mut();
    v.override_text_color = Some(INK);
    v.panel_fill = WHITE;
    v.window_fill = WHITE;
    v.widgets.noninteractive.bg_fill = WHITE;
    v.widgets.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, INK);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, SEPARATOR);
    v.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, INK);
    v.widgets.hovered.weak_bg_fill = MENU_HOVER;
    v.widgets.hovered.bg_fill = MENU_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::NONE;
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, INK);
    v.widgets.active.weak_bg_fill = MENU_ACTIVE;
    v.widgets.active.bg_fill = MENU_ACTIVE;
    v.widgets.active.bg_stroke = Stroke::NONE;
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, INK);
    ui.spacing_mut().button_padding = vec2(6.0, 2.0);
    ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
}

fn popup_style(ui: &mut Ui) {
    let v = ui.visuals_mut();
    v.override_text_color = Some(INK);
    v.panel_fill = WHITE;
    v.window_fill = WHITE;
    v.widgets.noninteractive.bg_fill = WHITE;
    v.widgets.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, INK);
    v.widgets.noninteractive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, INK);
    v.widgets.hovered.weak_bg_fill = MENU_HOVER;
    v.widgets.hovered.bg_fill = MENU_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::NONE;
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, INK);
    v.widgets.active.weak_bg_fill = MENU_ACTIVE;
    v.widgets.active.bg_fill = MENU_ACTIVE;
    v.widgets.active.bg_stroke = Stroke::NONE;
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, INK);
    ui.spacing_mut().button_padding = vec2(9.0, 3.0);
    ui.spacing_mut().item_spacing = vec2(2.0, 1.0);
}

fn menu_separator(ui: &mut Ui) {
    let old = ui.visuals().widgets.noninteractive.bg_stroke;
    ui.visuals_mut().widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, SEPARATOR);
    ui.separator();
    ui.visuals_mut().widgets.noninteractive.bg_stroke = old;
}

fn action_item(
    ui: &mut Ui,
    enabled: bool,
    label: &str,
    shortcut: Option<&str>,
    action: &mut Option<String>,
    value: &str,
) {
    let color = if enabled { INK } else { DISABLED_INK };
    let mut button = egui::Button::new(RichText::new(label).size(13.0).color(color));
    if let Some(shortcut) = shortcut {
        button = button.shortcut_text(RichText::new(shortcut).size(12.0).color(if enabled {
            MUTED
        } else {
            DISABLED_INK
        }));
    }
    if ui.add_enabled(enabled, button).clicked() {
        *action = Some(value.to_owned());
        ui.close();
    }
}

fn check_item(
    ui: &mut Ui,
    enabled: bool,
    checked: bool,
    label: &str,
    shortcut: Option<&str>,
    action: &mut Option<String>,
    value: &str,
) {
    let text = if checked {
        format!("✓ {label}")
    } else {
        format!("   {label}")
    };
    action_item(ui, enabled, &text, shortcut, action, value);
}

fn recent_body(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(286.0);

    if state.recent.is_empty() {
        let _ = ui.add_enabled(
            false,
            egui::Button::new(
                RichText::new("（无最近记录）")
                    .size(13.0)
                    .color(DISABLED_INK),
            ),
        );
    } else {
        for (i, path) in state.recent.iter().enumerate() {
            let name = path.file_name().and_then(|name| name.to_str()).map_or_else(
                || path.to_string_lossy().into_owned(),
                |name| name.to_owned(),
            );
            let name = shorten(&name, 42);
            let label = format!("{}. {name}", i + 1);
            action_item(
                ui,
                state.enabled,
                &label,
                None,
                action,
                &format!("recent:{i}"),
            );
        }
    }

    menu_separator(ui);
    action_item(
        ui,
        state.enabled && !state.recent.is_empty(),
        "清除最近记录",
        None,
        action,
        "clear_recent",
    );
}

fn file_body(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(286.0);

    let ready = state.enabled;
    let loaded = ready && state.loaded;
    action_item(ui, ready, "打开…", Some("Ctrl+O"), action, "open");
    let _ = ui.menu_button(top_label("最近打开"), |ui| {
        recent_body(ui, state, action)
    });
    action_item(
        ui,
        ready && !state.recent.is_empty(),
        "清除最近记录",
        None,
        action,
        "clear_recent",
    );
    menu_separator(ui);
    action_item(ui, loaded, "关闭压缩包", Some("F4"), action, "close");
    menu_separator(ui);
    action_item(ui, ready, "新建 ZIP 文件…", Some("Ctrl+N"), action, "pack");
    action_item(ui, ready, "新建 ZIP 文件夹…", None, action, "pack_dir");
    action_item(ui, ready, "其他格式压缩…", None, action, "advanced");
    action_item(ui, ready, "新建窗口", None, action, "new_window");
    action_item(ui, ready, "以管理员身份打开新窗口…", None, action, "admin");
    action_item(ui, loaded, "复制压缩包另存…", None, action, "save_as");
    // 自解压包只由普通 ZIP 生成，且生成后不会被本程序运行；详细校验交给 actions。
    action_item(ui, loaded, "生成自解压包…", None, action, "sfx");
    action_item(ui, loaded, "打开所在位置", None, action, "location");
    menu_separator(ui);
    action_item(ui, loaded, "校验压缩包", Some("Ctrl+T"), action, "verify");
    action_item(
        ui,
        loaded,
        "全部解压",
        Some("Ctrl+E"),
        action,
        "extract_all",
    );
    action_item(
        ui,
        loaded && state.selected,
        "解压选中项",
        None,
        action,
        "extract",
    );
    action_item(
        ui,
        loaded,
        "解压到同级新文件夹",
        None,
        action,
        "extract_here",
    );
    action_item(ui, loaded, "解压到桌面新文件夹", None, action, "desktop");
    menu_separator(ui);
    // 实验性省空间解压不依赖已打开的压缩包，支持单卷与传统/数字分片卷组；
    // 非 Windows 构建只显示为不可用。
    action_item(
        ui,
        ready && cfg!(all(windows, feature = "gui")),
        "省空间解压 ZIP（单卷/分卷）…",
        None,
        action,
        "space",
    );
    menu_separator(ui);
    action_item(ui, ready, "退出", Some("Ctrl+W"), action, "quit");
}

fn edit_body(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(238.0);

    let loaded = state.enabled && state.loaded;
    let edit = loaded && state.writable;
    action_item(ui, edit, "添加文件…", Some("Ins"), action, "add");
    action_item(ui, edit, "添加文件夹…", None, action, "add_dir");
    menu_separator(ui);
    action_item(
        ui,
        edit && state.selected,
        "删除",
        Some("Del"),
        action,
        "delete",
    );
    action_item(
        ui,
        edit && state.selected,
        "重命名",
        Some("F2"),
        action,
        "rename",
    );
    action_item(ui, edit, "新建文件夹", None, action, "mkdir");
    action_item(ui, edit, "压缩包注释…", Some("F8"), action, "comment");
    menu_separator(ui);
    action_item(
        ui,
        loaded && state.selected,
        "复制所选文件",
        None,
        action,
        "copy_files",
    );
    action_item(ui, edit, "粘贴文件…", None, action, "paste_files");
    action_item(
        ui,
        edit && state.selected,
        "编辑文本…",
        None,
        action,
        "edit_text",
    );
    menu_separator(ui);
    action_item(ui, loaded, "全选", Some("Ctrl+A"), action, "select_all");
    action_item(ui, loaded, "反向选择", None, action, "invert");
    action_item(
        ui,
        loaded && state.selected,
        "复制路径",
        Some("Ctrl+C"),
        action,
        "copy",
    );
    action_item(ui, loaded, "上一级", None, action, "up");
    action_item(ui, loaded && state.selected, "属性", None, action, "info");
}

fn find_body(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(238.0);

    let loaded = state.enabled && state.loaded;
    action_item(ui, loaded, "查找文件…", Some("Ctrl+F"), action, "search");
    action_item(ui, loaded, "跨目录查找（切换）", None, action, "global");
}

fn options_body(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(220.0);

    let ready = state.enabled;
    action_item(ui, ready, "设置…", Some("F5"), action, "settings");
    menu_separator(ui);
    action_item(ui, ready, "资源管理器与默认应用…", None, action, "system");
    let _ = ui.menu_button(top_label("代码页"), |ui| {
        codepage_body(ui, state, action)
    });
}

fn view_body(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(236.0);

    let ready = state.enabled;
    let loaded = ready && state.loaded;
    action_item(ui, loaded, "树形列表", Some("F7"), action, "tree");
    action_item(ui, loaded, "详细 / 简洁切换", None, action, "details");
    action_item(ui, loaded, "精确 / 易读大小", None, action, "sizes");
    menu_separator(ui);
    check_item(
        ui,
        ready,
        state.status,
        "显示状态栏",
        None,
        action,
        "status",
    );
    let _ = ui.menu_button(top_label("工具栏"), |ui| {
        popup_style(ui);
        ui.set_min_width(160.0);
        for (code, label) in [(0u8, "隐藏"), (1, "小图标"), (2, "大图标")] {
            let value = format!("toolbar:{code}");
            check_item(
                ui,
                state.enabled,
                state.toolbar == code,
                label,
                Some(match code {
                    0 => "0",
                    1 => "1",
                    _ => "2",
                }),
                action,
                &value,
            );
        }
    });
    check_item(
        ui,
        ready,
        state.topmost,
        "窗口置顶",
        None,
        action,
        "topmost",
    );
    menu_separator(ui);
    action_item(ui, loaded, "刷新", None, action, "refresh");
}

fn help_body(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(206.0);

    let ready = state.enabled;
    action_item(ui, ready, "帮助主题", Some("F1"), action, "help");
    action_item(ui, ready, "关于", None, action, "about");
}

fn codepage_body(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(226.0);

    for (label, code) in CODEPAGES {
        let value = format!("codepage:{code}");
        check_item(
            ui,
            state.enabled && state.loaded,
            state.codepage == code,
            label,
            Some(match code {
                0 => "0",
                65001 => "65001",
                936 => "936",
                950 => "950",
                932 => "932",
                949 => "949",
                1250 => "1250",
                1251 => "1251",
                1252 => "1252",
                1253 => "1253",
                1254 => "1254",
                1255 => "1255",
                1256 => "1256",
                1257 => "1257",
                _ => "874",
            }),
            action,
            &value,
        );
    }
}

fn open_menu(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(286.0);
    action_item(
        ui,
        state.enabled,
        "打开压缩包…",
        Some("Ctrl+O"),
        action,
        "open",
    );
    menu_separator(ui);
    let _ = ui.menu_button(top_label("最近打开"), |ui| {
        recent_body(ui, state, action)
    });
    action_item(
        ui,
        state.enabled && !state.recent.is_empty(),
        "清除最近记录",
        None,
        action,
        "clear_recent",
    );
}

fn extract_menu(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(278.0);
    let loaded = state.enabled && state.loaded;
    action_item(
        ui,
        loaded,
        "全部解压…",
        Some("Ctrl+E"),
        action,
        "extract_all",
    );
    action_item(
        ui,
        loaded && state.selected,
        "解压选中项…",
        None,
        action,
        "extract",
    );
    menu_separator(ui);
    action_item(
        ui,
        loaded,
        "解压到同级新文件夹",
        None,
        action,
        "extract_here",
    );
    action_item(ui, loaded, "解压到桌面新文件夹", None, action, "desktop");
}

fn create_menu(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(250.0);
    action_item(
        ui,
        state.enabled,
        "新建 ZIP 文件…",
        Some("Ctrl+N"),
        action,
        "pack",
    );
    action_item(
        ui,
        state.enabled,
        "新建 ZIP 文件夹…",
        None,
        action,
        "pack_dir",
    );
    menu_separator(ui);
    action_item(ui, state.enabled, "其他格式压缩…", None, action, "advanced");
}

fn add_menu(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(238.0);
    let edit = state.enabled && state.loaded && state.writable;
    action_item(ui, edit, "添加文件…", Some("Ins"), action, "add");
    action_item(ui, edit, "添加文件夹…", None, action, "add_dir");
}

fn toolbar(ui: &mut Ui, rect: Rect, state: &State<'_>, action: &mut Option<String>) {
    ui.painter().hline(
        rect.x_range(),
        rect.top() + 0.5,
        Stroke::new(1.0_f32, EDGE_BLUE),
    );

    let gap = 2.0;
    // 常规窗口约 100-116 像素；极窄时稍微压缩，保证 8 个按钮都完整可见。
    let width = ((rect.width() - 8.0 - 7.0 * gap) / 8.0).clamp(88.0, 116.0);
    let height = (rect.height() - 4.0).max(1.0);
    let icon_size = if rect.height() > 72.0 { 40.0 } else { 27.0 };
    let font = FontId::proportional(16.0);

    let mut x = rect.left() + 4.0;
    for (i, label) in [
        "打开",
        "解压",
        "新建",
        "添加",
        "删除",
        "测试",
        "查看",
        "代码页",
    ]
    .into_iter()
    .enumerate()
    {
        let button = Rect::from_min_size(egui::pos2(x, rect.top() + 2.0), vec2(width, height));
        x += width + gap;

        let enabled = match i {
            0 | 2 | 6 => state.enabled,
            1 | 5 | 7 => state.enabled && state.loaded,
            3 => state.enabled && state.loaded && state.writable,
            _ => state.enabled && state.loaded && state.writable && state.selected,
        };

        let split = i < 4;
        let arrow_w = if split { 18.0 } else { 0.0 };
        let main_rect = Rect::from_min_max(
            button.min,
            egui::pos2(button.right() - arrow_w, button.bottom()),
        );
        let arrow_rect = Rect::from_min_max(
            egui::pos2(button.right() - arrow_w, button.top()),
            button.max,
        );

        let main_id = ui.make_persistent_id(("nz_chrome_main", i));
        let main_resp = ui.interact(
            main_rect,
            main_id,
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        if enabled && main_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let main_pressed = enabled && main_resp.is_pointer_button_down_on();
        let main_hovered = enabled && main_resp.hovered();
        paint_button_face(ui.painter(), main_rect, main_hovered, main_pressed);

        let arrow_resp = if split {
            let resp = ui.interact(
                arrow_rect,
                ui.make_persistent_id(("nz_chrome_arrow", i)),
                if enabled {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            );
            if enabled && resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let pressed = enabled && resp.is_pointer_button_down_on();
            let hovered = enabled && resp.hovered();
            paint_button_face(ui.painter(), arrow_rect, hovered, pressed);
            ui.painter().line_segment(
                [
                    egui::pos2(button.right() - arrow_w, button.top() + 7.0),
                    egui::pos2(button.right() - arrow_w, button.bottom() - 7.0),
                ],
                Stroke::new(1.0_f32, Color32::from_white_alpha(70)),
            );
            Some(resp)
        } else {
            None
        };

        let ink = if enabled {
            WHITE
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, 112)
        };
        let label_color = if enabled {
            WHITE
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, 126)
        };

        let icon_c = egui::pos2(
            main_rect.center().x,
            button.top() + if rect.height() > 72.0 { 28.0 } else { 19.0 },
        );
        icon(ui.painter(), icon_c, icon_size / 40.0, i, ink);

        let label_pos = egui::pos2(
            main_rect.center().x,
            button.bottom() - if rect.height() > 72.0 { 13.0 } else { 11.0 },
        );
        ui.painter().text(
            label_pos + vec2(0.5, 0.5),
            Align2::CENTER_CENTER,
            label,
            font.clone(),
            Color32::from_black_alpha(48),
        );
        ui.painter().text(
            label_pos,
            Align2::CENTER_CENTER,
            label,
            font.clone(),
            label_color,
        );

        if split {
            let c = arrow_rect.center();
            let stroke = Stroke::new(1.6_f32, ink);
            ui.painter().line_segment(
                [egui::pos2(c.x - 3.5, c.y - 1.5), egui::pos2(c.x, c.y + 2.0)],
                stroke,
            );
            ui.painter().line_segment(
                [egui::pos2(c.x, c.y + 2.0), egui::pos2(c.x + 3.5, c.y - 1.5)],
                stroke,
            );
        }

        if i < 6 && main_resp.clicked() {
            *action = Some(
                match i {
                    0 => "open",
                    1 => {
                        if state.selected {
                            "extract"
                        } else {
                            "extract_all"
                        }
                    }
                    2 => "pack",
                    3 => "add",
                    4 => "delete",
                    _ => "verify",
                }
                .to_owned(),
            );
        }

        if enabled {
            let popup = match i {
                0..=3 => arrow_resp.as_ref(),
                6 => Some(&main_resp),
                7 => Some(&main_resp),
                _ => None,
            };
            if let Some(response) = popup {
                let _ = egui::Popup::menu(response).show(|ui| match i {
                    0 => open_menu(ui, state, action),
                    1 => extract_menu(ui, state, action),
                    2 => create_menu(ui, state, action),
                    3 => add_menu(ui, state, action),
                    6 => view_body(ui, state, action),
                    _ => codepage_body(ui, state, action),
                });
            }
        }
    }
}

fn paint_button_face(painter: &egui::Painter, rect: Rect, hovered: bool, pressed: bool) {
    if pressed {
        painter.rect_filled(
            rect.shrink(1.0),
            CornerRadius::same(3),
            Color32::from_black_alpha(34),
        );
    } else if hovered {
        painter.rect_filled(
            rect.shrink(1.0),
            CornerRadius::same(3),
            Color32::from_white_alpha(28),
        );
    }
}

fn paint_gradient(painter: &egui::Painter, rect: Rect) {
    let mut mesh = egui::Mesh::default();
    let uv = egui::pos2(0.0, 0.0);
    for (pos, color) in [
        (rect.left_top(), TOP_BLUE),
        (rect.right_top(), TOP_BLUE),
        (rect.right_bottom(), BOTTOM_BLUE),
        (rect.left_bottom(), BOTTOM_BLUE),
    ] {
        mesh.vertices.push(egui::epaint::Vertex { pos, uv, color });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
}

fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn icon(p: &egui::Painter, c: Pos2, s: f32, kind: usize, ink: Color32) {
    let stroke = Stroke::new((1.9 * s).max(1.1), ink);
    let thin = Stroke::new((1.5 * s).max(1.0), ink);

    match kind {
        0 => {
            polygon(
                p,
                c,
                s,
                &[
                    (-17.0, -12.0),
                    (-7.0, -12.0),
                    (-3.0, -8.0),
                    (17.0, -8.0),
                    (17.0, 12.0),
                    (-17.0, 12.0),
                ],
                stroke,
            );
            polygon(
                p,
                c,
                s,
                &[(-15.0, 12.0), (-11.0, -2.0), (19.0, -2.0), (14.0, 12.0)],
                stroke,
            );
        }
        1 => {
            rect_stroke(p, c, s, (-14.0, -18.0, 14.0, 4.0), 2.0, stroke);
            line(p, c, s, &[(0.0, -16.0), (0.0, 1.0)], thin);
            for y in [-13.0, -10.0, -7.0, -4.0, -1.0] {
                line(p, c, s, &[(-4.0, y), (4.0, y)], thin);
            }
            line(p, c, s, &[(0.0, 7.0), (0.0, 17.0)], stroke);
            line(p, c, s, &[(-5.0, 12.0), (0.0, 17.0), (5.0, 12.0)], stroke);
        }
        2 => {
            polygon(
                p,
                c,
                s,
                &[(-16.0, -3.0), (16.0, -3.0), (16.0, 15.0), (-16.0, 15.0)],
                stroke,
            );
            polygon(
                p,
                c,
                s,
                &[(-16.0, -3.0), (-11.0, -11.0), (16.0, -11.0), (16.0, -3.0)],
                stroke,
            );
            line(p, c, s, &[(11.0, 4.0), (11.0, 14.0)], stroke);
            line(p, c, s, &[(6.0, 9.0), (16.0, 9.0)], stroke);
        }
        3 => {
            polygon(
                p,
                c,
                s,
                &[
                    (-11.0, -17.0),
                    (-3.0, -17.0),
                    (9.0, -5.0),
                    (9.0, 17.0),
                    (-11.0, 17.0),
                ],
                stroke,
            );
            line(p, c, s, &[(-3.0, -17.0), (-3.0, -5.0), (9.0, -5.0)], thin);
            line(p, c, s, &[(0.0, 4.0), (0.0, 14.0)], stroke);
            line(p, c, s, &[(-5.0, 9.0), (5.0, 9.0)], stroke);
        }
        4 => {
            polygon(
                p,
                c,
                s,
                &[
                    (-11.0, -17.0),
                    (-3.0, -17.0),
                    (9.0, -5.0),
                    (9.0, 17.0),
                    (-11.0, 17.0),
                ],
                stroke,
            );
            line(p, c, s, &[(-3.0, -17.0), (-3.0, -5.0), (9.0, -5.0)], thin);
            line(p, c, s, &[(-5.0, 9.0), (5.0, 9.0)], stroke);
        }
        5 => {
            polygon(
                p,
                c,
                s,
                &[
                    (1.0, -18.0),
                    (-10.0, 2.0),
                    (-2.0, 2.0),
                    (-4.0, 18.0),
                    (10.0, -4.0),
                    (1.0, -4.0),
                ],
                stroke,
            );
        }
        6 => {
            for y in [-10.0, 0.0, 10.0] {
                p.circle_filled(sc(c, s, -13.0, y), 1.9 * s, ink);
                line(p, c, s, &[(-7.0, y), (15.0, y)], thin);
            }
        }
        _ => {
            p.circle_stroke(c, 15.0 * s, stroke);
            let half = |y: f32| (225.0 - y * y).sqrt();
            for y in [-8.0, 0.0, 8.0] {
                line(p, c, s, &[(-half(y), y), (half(y), y)], thin);
            }
            let pts: Vec<Pos2> = (0..=48)
                .map(|i| {
                    let a = i as f32 / 48.0 * std::f32::consts::TAU;
                    sc(c, s, 6.5 * a.cos(), 15.0 * a.sin())
                })
                .collect();
            p.add(egui::Shape::line(pts, thin));
        }
    }
}

fn sc(c: Pos2, s: f32, x: f32, y: f32) -> Pos2 {
    egui::pos2(c.x + x * s, c.y + y * s)
}

fn line(p: &egui::Painter, c: Pos2, s: f32, points: &[(f32, f32)], stroke: Stroke) {
    p.add(egui::Shape::line(
        points.iter().map(|&(x, y)| sc(c, s, x, y)).collect(),
        stroke,
    ));
}

fn polygon(p: &egui::Painter, c: Pos2, s: f32, points: &[(f32, f32)], stroke: Stroke) {
    p.add(egui::Shape::closed_line(
        points.iter().map(|&(x, y)| sc(c, s, x, y)).collect(),
        stroke,
    ));
}

fn rect_stroke(
    p: &egui::Painter,
    c: Pos2,
    s: f32,
    (x0, y0, x1, y1): (f32, f32, f32, f32),
    radius: f32,
    stroke: Stroke,
) {
    let rect = Rect::from_min_max(sc(c, s, x0, y0), sc(c, s, x1, y1));
    p.rect_stroke(
        rect,
        CornerRadius::same((radius * s).round().max(0.0) as u8),
        stroke,
        StrokeKind::Inside,
    );
}
