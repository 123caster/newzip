//! 顶部文字菜单。
//!
//! 本模块只负责显示与动作名称，不执行任何业务，也不处理快捷键。

use eframe::egui::{
    self, Align, Color32, CornerRadius, Layout, Rect, RichText, Stroke, Ui, UiBuilder, vec2,
};

pub(super) const MENU_H: f32 = 26.0;

const WHITE: Color32 = Color32::WHITE;
const INK: Color32 = Color32::from_rgb(0x1C, 0x1C, 0x1C);
const MUTED: Color32 = Color32::from_rgb(0x70, 0x78, 0x80);
const DISABLED_INK: Color32 = Color32::from_rgb(0xA7, 0xAD, 0xB3);
const MENU_HOVER: Color32 = Color32::from_rgb(0xDC, 0xEC, 0xFA);
const MENU_ACTIVE: Color32 = Color32::from_rgb(0xC7, 0xE1, 0xF7);
const SEPARATOR: Color32 = Color32::from_rgb(0xD9, 0xDF, 0xE5);

/// 顶栏与弹出菜单的语义配色。
///
/// 浅色沿用上面的原始常量（与历史版本逐像素一致）；深色取自
/// [`theme::Palette`] 的语义槽位，保证菜单文字、悬停与分隔线在暗色下同样可读，
/// 绝不出现"深色底 + 深色字"的死角。
#[derive(Clone, Copy)]
struct Skin {
    /// 顶栏 / 弹出菜单底。
    bg: Color32,
    ink: Color32,
    muted: Color32,
    disabled: Color32,
    hover: Color32,
    active: Color32,
    separator: Color32,
}

impl Skin {
    fn current(ctx: &egui::Context) -> Self {
        let p = crate::theme::Palette::current(ctx);
        if p.dark {
            Self {
                bg: p.panel,
                ink: p.text,
                muted: p.text_muted,
                disabled: p.text_faint,
                hover: p.hover,
                active: p.selected,
                separator: p.separator,
            }
        } else {
            Self {
                bg: WHITE,
                ink: INK,
                muted: MUTED,
                disabled: DISABLED_INK,
                hover: MENU_HOVER,
                active: MENU_ACTIVE,
                separator: SEPARATOR,
            }
        }
    }
}

/// 代码页清单（标签, 数字）；历史模块用它校验「上次代码页」。
pub(super) const CODEPAGES: [(&str, u32); 15] = [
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
    pub topmost: bool,
    pub status: bool,
    pub codepage: u32,
    /// 「退出后保留最近记录」勾选状态；默认关闭。
    pub keep_recent: bool,
    /// 上次手选的非默认合法代码页；仅用于菜单显示，点击才重读。
    pub last_codepage: Option<u32>,
}

/// 绘制整块顶栏。调用方须提供足额 `max_rect`，宽度会铺满。
///
/// 顶端始终展开（与侧栏、首页状态无关）；最右侧固定一个「设置」直按钮，
/// 与「选项 → 设置…」及 F5 走同一条 `settings` 动作。
pub(crate) fn show(ui: &mut egui::Ui, state: State<'_>) -> Option<String> {
    let skin = Skin::current(ui.ctx());
    let full = ui.max_rect();
    let body = Rect::from_min_size(full.min, vec2(full.width(), MENU_H));

    ui.painter()
        .rect_filled(body, CornerRadius::same(0), skin.bg);

    let mut action = None;
    // 菜单条与最右的「设置」直按钮各占一块矩形，互不重叠。
    let button_w = 62.0_f32.min(body.width() * 0.25);
    let menu_rect = Rect::from_min_size(
        body.min,
        vec2((body.width() - button_w - 6.0).max(0.0), MENU_H),
    );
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
                let _ = ui.menu_button(top_label("工具(T)"), |ui| {
                    tools_body(ui, &state, &mut action);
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

    // 菜单条最右：直接打开设置中心，与「选项 → 设置…」和 F5 完全一致。
    // 单独占一条右对齐的窄条，绝不会被菜单项挤走或换行。
    let right = Rect::from_min_size(
        egui::pos2(body.right() - button_w - 6.0, body.top()),
        vec2(button_w, MENU_H),
    );
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(right)
            .layout(Layout::right_to_left(Align::Center)),
        |ui| {
            top_style(ui);
            let tip = if state.enabled {
                "设置（F5）"
            } else {
                "先处理当前任务或确认框"
            };
            let button = egui::Button::new(top_label("设置")).min_size(vec2(0.0, MENU_H - 8.0));
            if ui
                .add_enabled(state.enabled, button)
                .on_hover_text(tip)
                .on_disabled_hover_text(tip)
                .clicked()
            {
                action = Some("settings".to_owned());
            }
        },
    );

    action
}

fn top_label(text: &str) -> RichText {
    // 颜色由顶栏 / 弹出菜单的 `override_text_color` 决定（见 `top_style`），
    // 这里不写死颜色，深浅两种主题都保持可读。
    RichText::new(text).size(15.0)
}

fn top_style(ui: &mut Ui) {
    let skin = Skin::current(ui.ctx());
    let v = ui.visuals_mut();
    v.override_text_color = Some(skin.ink);
    v.panel_fill = skin.bg;
    v.window_fill = skin.bg;
    v.widgets.noninteractive.bg_fill = skin.bg;
    v.widgets.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, skin.ink);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, skin.separator);
    v.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, skin.ink);
    v.widgets.hovered.weak_bg_fill = skin.hover;
    v.widgets.hovered.bg_fill = skin.hover;
    v.widgets.hovered.bg_stroke = Stroke::NONE;
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, skin.ink);
    v.widgets.active.weak_bg_fill = skin.active;
    v.widgets.active.bg_fill = skin.active;
    v.widgets.active.bg_stroke = Stroke::NONE;
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, skin.ink);
    ui.spacing_mut().button_padding = vec2(6.0, 2.0);
    ui.spacing_mut().item_spacing = vec2(5.0, 0.0);
}

fn popup_style(ui: &mut Ui) {
    let skin = Skin::current(ui.ctx());
    let v = ui.visuals_mut();
    v.override_text_color = Some(skin.ink);
    v.panel_fill = skin.bg;
    v.window_fill = skin.bg;
    v.widgets.noninteractive.bg_fill = skin.bg;
    v.widgets.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, skin.ink);
    v.widgets.noninteractive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, skin.ink);
    v.widgets.hovered.weak_bg_fill = skin.hover;
    v.widgets.hovered.bg_fill = skin.hover;
    v.widgets.hovered.bg_stroke = Stroke::NONE;
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, skin.ink);
    v.widgets.active.weak_bg_fill = skin.active;
    v.widgets.active.bg_fill = skin.active;
    v.widgets.active.bg_stroke = Stroke::NONE;
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, skin.ink);
    ui.spacing_mut().button_padding = vec2(9.0, 3.0);
    ui.spacing_mut().item_spacing = vec2(2.0, 1.0);
}

fn menu_separator(ui: &mut Ui) {
    let skin = Skin::current(ui.ctx());
    let old = ui.visuals().widgets.noninteractive.bg_stroke;
    ui.visuals_mut().widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, skin.separator);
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
    let skin = Skin::current(ui.ctx());
    let color = if enabled { skin.ink } else { skin.disabled };
    let mut button = egui::Button::new(RichText::new(label).size(13.0).color(color));
    if let Some(shortcut) = shortcut {
        button = button.shortcut_text(RichText::new(shortcut).size(12.0).color(if enabled {
            skin.muted
        } else {
            skin.disabled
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
        let skin = Skin::current(ui.ctx());
        let _ = ui.add_enabled(
            false,
            egui::Button::new(
                RichText::new("（无最近记录）")
                    .size(13.0)
                    .color(skin.disabled),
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
    menu_separator(ui);
    // 默认关闭：只有勾选后才允许把最近记录写到磁盘。
    check_item(
        ui,
        state.enabled,
        state.keep_recent,
        "退出后保留最近记录",
        None,
        action,
        "toggle_keep_recent",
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
    // 未指明格式的入口（Ctrl+N）按设置中心的默认压缩格式建包：默认 ZIP 且
    // 标准等级、不分卷、不校验时走主界面 ZIP 面板（可设 AES-256 密码）。
    action_item(ui, ready, "新建压缩包…", Some("Ctrl+N"), action, "pack");
    // 显式命令固定格式：新建 ZIP 一定生成 ZIP，新建 7Z 一定生成 7Z。
    action_item(ui, ready, "新建 ZIP 文件…", None, action, "pack_zip");
    action_item(ui, ready, "新建 ZIP 文件夹…", None, action, "pack_zip_dir");
    action_item(ui, ready, "新建 7Z 压缩包…", None, action, "pack_7z");
    action_item(ui, ready, "新建 7Z 文件夹…", None, action, "pack_7z_dir");
    action_item(ui, ready, "其他格式压缩…", None, action, "advanced");
    action_item(ui, ready, "新建窗口", None, action, "new_window");
    action_item(
        ui,
        ready,
        "以管理员身份打开新窗口…",
        Some("Ctrl+Shift+A"),
        action,
        "admin",
    );
    action_item(ui, loaded, "复制压缩包另存…", None, action, "save_as");
    // 另存为 ZIP：把 RAR/7Z/TAR 等只读容器转换为新 ZIP；普通 ZIP 由 actions 拒绝。
    action_item(ui, loaded, "另存为 ZIP…", None, action, "convert");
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
    // 智能解压按包内结构挑目标；已有目录只进冲突预览，新目录须先确认完整路径。
    action_item(ui, loaded, "智能解压到此处…", None, action, "smart_extract");
    // 合并解压写入用户选定的已有文件夹；是否覆盖、如何处理同名文件由确认面板决定。
    action_item(
        ui,
        loaded,
        "合并解压到已有文件夹…",
        None,
        action,
        "merge_extract",
    );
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
    action_item(
        ui,
        edit && state.selected,
        "用外部编辑器编辑…",
        None,
        action,
        "edit_external",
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

fn tools_body(ui: &mut Ui, state: &State<'_>, action: &mut Option<String>) {
    popup_style(ui);
    ui.set_min_width(238.0);

    let ready = state.enabled;
    // 修复损坏的 ZIP 与是否已打开压缩包无关：入口自行选择源包与新包路径。
    action_item(ui, ready, "修复损坏的 ZIP…", None, action, "repair");
    menu_separator(ui);
    // AMSI 扫描只读当前压缩包的原始字节；判定由系统防护软件给出。
    let loaded = ready && state.loaded;
    action_item(ui, loaded, "恶意软件扫描（AMSI）…", None, action, "scan");
    // 逐项扫描会解出包内每个文件再送检，跳过项单独计数；与整包扫描并列。
    action_item(
        ui,
        loaded,
        "逐项扫描包内文件（AMSI）…",
        None,
        action,
        "scan_entries",
    );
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

    // 自动检测只是触发一次后台识别，实际代码页由识别结果决定，因此这里不画
    // 勾选状态；识别不出或存在歧义时会提示手动选择。
    action_item(
        ui,
        state.enabled && state.loaded,
        "自动检测（仅浏览）",
        Some("自动"),
        action,
        "codepage:auto",
    );
    menu_separator(ui);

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

    // 上次手选的非默认代码页：只显示条目，点击后才按既有 `codepage:N` 重新读取，
    // 绝不自动应用到任何压缩包。
    if let Some(codepage) = state.last_codepage {
        menu_separator(ui);
        let value = format!("codepage:{codepage}");
        action_item(
            ui,
            state.enabled && state.loaded,
            &format!("上次代码页 {codepage}"),
            None,
            action,
            &value,
        );
    }
}

fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}
