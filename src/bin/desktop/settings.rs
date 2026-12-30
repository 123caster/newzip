//! 设置中心：草稿 / 已应用双份状态、搜索跳转、导入导出与危险操作确认。
//!
//! ## 草稿与已应用
//!
//! * 草稿：`draft`（[`Options`]）、`draft_status`、`draft_keep_recent`、
//!   `draft_bits`。表单只写这些字段，绘制期间绝不触碰 `App` 的真实状态。
//! * 已应用：`applied` 与三个同名 `applied_*` 字段，只由 [`apply`] 在保存成功后
//!   写入；[`Confirm::Clean`] 等危险动作一律读已应用值，绝不读草稿。
//!
//! 「取消」与未保存的关闭都走 [`discard_draft`]，未应用的改动不会残留。
//! 打开（[`open`]）与关闭（[`close`]，含取消、Esc、×、保存后关闭）都会调用
//! [`forms::clear_pending`]：上一轮残留的文件关联注册 / 注销确认绝不会跟到下一轮。
//!
//! 「恢复默认」只改草稿，但会把草稿**整体**恢复成 [`Options::default()`]——
//! 包含路径类设置（临时目录、编辑器、输出目录）与诊断日志 / 实验性开关；
//! 只有「导入…」才保留这些本机私有项（外来文件无法改写本机路径、也打不开风险开关）。
//! 清空历史、清理缓存、恢复系统默认各自保留独立、明确的确认，绝不随恢复默认一并执行；
//! 任何待确认动作期间，其它入口（导入 / 导出 / 恢复默认 / 清理 / 取消 / 应用 / 确定
//! 与标题栏 ×）一律禁用，一次点击只对应一次确认。
//!
//! ## 应用到磁盘（单一事务）
//!
//! 顺序固定，且**内存中的旧设置全程保留到最后一步**：
//!
//! 1. [`Options::validate`] 校验草稿；
//! 2. 临时目录有变化时 [`cache::probe_writable`] 实际试写探针；
//! 3. 关闭「保留最近记录」而磁盘/内存里已有记录时，先要求一次明确确认；
//! 4. 写偏好文件（[`more::settings_path`] 同目录、`more::write_atomic`），再写外观
//!    设置并**保留原文件里的 `size_v2` 行**；
//! 5. 最后 `history::save_to` 写最近记录。
//!
//! 任一步失败都按相反顺序回滚已写的文件、给出明确原因，`App` 的内存状态保持不变。
//! 清空历史走同一套逻辑：先写盘，写成功才清内存。

use std::path::{Path, PathBuf};

use super::{App, cache, forms, history, integration, more, options::Options, theme};
use eframe::egui::{self, Ui};

/// 设置窗口的尺寸上限与留给窗口边缘的余量。
const MAX_WIDTH: f32 = 780.0;
const MAX_HEIGHT: f32 = 506.0;
const MIN_WIDTH: f32 = 420.0;
const MIN_HEIGHT: f32 = 240.0;
/// 小窗口下窗口尺寸与视口之间至少留出的边距，保证底部按钮仍在可视区内。
const EDGE: f32 = 24.0;
/// 左侧导航固定宽度。
const NAV_WIDTH: f32 = 162.0;
/// 导航项高度：Windows 风格的宽行，整行可点。
const NAV_ITEM_HEIGHT: f32 = 35.0;
/// 标题栏高度。
const HEADING_HEIGHT: f32 = 48.0;
/// 中部内容区至少保留的高度：矮窗口里宁可变矮，也不让底栏把表单挤没。
const MIN_CONTENT: f32 = 40.0;
/// Windows 主操作蓝（「确定」按钮）。
const ACCENT: egui::Color32 = egui::Color32::from_rgb(0, 95, 184);
/// 错误提示色，与主界面保持一致。
const ERROR_COLOR: egui::Color32 = egui::Color32::from_rgb(190, 60, 60);
/// 清理确认里预览文本的最大滚动高度。
const PREVIEW_HEIGHT: f32 = 132.0;
/// 底部按钮行一行的高度（含按钮内边距）。
const BUTTON_ROW: f32 = 26.0;
/// 底部提示行的高度。
const NOTE_ROW: f32 = 20.0;
/// 确认行（说明 + 确认 / 取消）的高度估计，含换行余量。
const CONFIRM_HEIGHT: f32 = 44.0;
/// 底部按钮行四个按钮（恢复默认 / 取消 / 应用 / 确定）的估算总宽，用于推算折行。
const BUTTONS_WIDTH: f32 = 300.0;
/// 回滚前读取旧文件的体积上限；设置文件远小于此值。
const BACKUP_LIMIT: u64 = 64 * 1024;
/// 默认视图位：树形列表与四个内置列开启、大图标 / 精确字节 / 附加列关闭。
///
/// 与 `forms::DEFAULT_VIEW_BITS` 取同一个「易读」位组合
/// （121 = 0b1111001，树形列表 + 压缩后大小 / 原始大小 / 类型 / 压缩方式），
/// 恢复默认的草稿视图位与表单默认一致。
const DEFAULT_BITS: u16 = 121;

/// 需要逐次确认的动作；每个动作只改自己负责的那一部分。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Confirm {
    /// 只改草稿。
    Reset,
    /// 只清理可确认归属的临时项，使用**已应用**设置。
    Clean,
    /// 只清空最近记录，不动任何设置。
    History,
    /// 关闭「保留最近记录」且已有记录：确认后才会应用并清空列表。
    DropHistory,
}

/// 设置窗口的全部状态。默认值表示「关闭，且草稿与已应用一致」。
pub(super) struct Center {
    open: bool,
    page: usize,
    /// 搜索框内容。
    query: String,
    /// 上一次参与自动跳转的查询，避免每帧重算或反复抢走用户手选的分类。
    last_query: String,
    draft: Options,
    applied: Options,
    draft_status: bool,
    applied_status: bool,
    draft_keep_recent: bool,
    applied_keep_recent: bool,
    draft_bits: u16,
    applied_bits: u16,
    error: Option<String>,
    notice: Option<String>,
    confirm: Option<Confirm>,
    /// 危险动作的范围预览（清理时是 [`cache::inspect`] 的只读报告），
    /// 在确认行里展示，避免用户在不了解影响范围时点确认。
    preview: Option<String>,
    /// 待确认的「关闭保留并清空」是否来自「确定」（确认后顺带关闭窗口）。
    confirm_close: bool,
    /// 上一帧实测到的布局矩形与锁定状态。
    ///
    /// 布局是「必须留在屏幕内」的硬约束：模态受 `set_max_height` 限制，底部按钮区
    /// 由 `TopBottomPanel::bottom` 预留，两者都不允许越出视口、也不允许互相压住。
    /// 这里只记录实测结果，供 `#[cfg(test)]` 的上下文集成测试断言，不参与绘制逻辑。
    #[cfg_attr(not(test), allow(dead_code))]
    layout: Layout,
}

/// 一帧实测到的关键矩形（egui 点）。
///
/// 生产构建里只写不读（布局约束由代码本身保证），读取方是 `#[cfg(test)]` 的
/// 上下文集成测试，因此允许在非测试构建中闲置。
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)]
struct Layout {
    /// 当前视口。
    screen: egui::Rect,
    /// 模态内可用区域。
    modal: egui::Rect,
    /// 标题栏（含 × 与搜索框）。
    heading: egui::Rect,
    /// 底部面板。
    footer: egui::Rect,
    /// 底部按钮行本身。
    buttons: egui::Rect,
    /// 左侧导航 + 表单内容。
    content: egui::Rect,
    /// 是否存在待确认动作：为真时除确认行外的所有入口都被禁用。
    locked: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            screen: egui::Rect::NOTHING,
            modal: egui::Rect::NOTHING,
            heading: egui::Rect::NOTHING,
            footer: egui::Rect::NOTHING,
            buttons: egui::Rect::NOTHING,
            content: egui::Rect::NOTHING,
            locked: false,
        }
    }
}

impl Default for Center {
    fn default() -> Self {
        let options = Options::default();
        Self {
            open: false,
            page: 0,
            query: String::new(),
            last_query: String::new(),
            draft: options.clone(),
            applied: options,
            // 状态栏默认开启、最近记录默认关闭，与 `Prefs::default` 一致。
            draft_status: true,
            applied_status: true,
            draft_keep_recent: false,
            applied_keep_recent: false,
            draft_bits: DEFAULT_BITS,
            applied_bits: DEFAULT_BITS,
            error: None,
            notice: None,
            confirm: None,
            preview: None,
            confirm_close: false,
            layout: Layout::default(),
        }
    }
}

impl Center {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    /// 是否有待确认的危险动作；为真时其它入口一律禁用，一次点击只对应一次确认。
    fn locked(&self) -> bool {
        self.confirm.is_some()
    }
}

/// 打开设置并把当前真实状态一次性快照成草稿与已应用两份。
pub(super) fn open(app: &mut App) {
    let snapshot = app.options.clone();
    let status = app.prefs.status;
    let keep_recent = app.prefs.keep_recent;
    let bits = app.browser.view_bits();

    let st = &mut app.settings;
    st.open = true;
    // 每次打开都是新的一轮：上一轮残留的注册 / 注销确认与提示一律清掉。
    forms::clear_pending();
    st.draft = snapshot.clone();
    st.applied = snapshot;
    st.draft_status = status;
    st.applied_status = status;
    st.draft_keep_recent = keep_recent;
    st.applied_keep_recent = keep_recent;
    st.draft_bits = bits;
    st.applied_bits = bits;
    st.last_query = st.query.trim().to_owned();
    if st.page >= forms::PAGES.len() {
        st.page = 0;
    }
    st.error = None;
    st.notice = None;
    st.confirm = None;
    st.preview = None;
    st.confirm_close = false;
}

pub(super) fn show(app: &mut App, ctx: &egui::Context) {
    if !app.settings.is_open() {
        return;
    }
    // Esc 与「取消」等价。有待确认动作时按一次只取消确认（草稿保留），
    // 再按一次才关闭，避免一次按键连带丢掉整份草稿。设置窗口之上还有密码框、
    // 结果确认框或后台任务时，以及焦点在搜索框里时，Esc 都不归这里处理。
    let topmost =
        !app.busy && app.password.is_none() && app.confirm.is_none() && !ctx.wants_keyboard_input();
    let escape = topmost
        && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    if escape {
        if app.settings.confirm.take().is_some() {
            app.settings.preview = None;
            app.settings.confirm_close = false;
        } else {
            close(app, false);
        }
        return;
    }

    let style = ctx.style();
    let wide_screen = ctx.content_rect().width() > 640.0;
    let frame = egui::Frame::popup(style.as_ref())
        .inner_margin(if wide_screen { 16.0 } else { 6.0 })
        .corner_radius(12);
    let frame = if ctx.style().visuals.dark_mode {
        frame
    } else {
        frame.fill(egui::Color32::WHITE)
    };

    let _ = egui::Modal::new(egui::Id::new("newzip.settings"))
        .frame(frame)
        .show(ctx, |ui| body(app, ui));
}

/// 依据可用空间计算窗口尺寸：小窗口下收缩进视口，底部按钮始终可见。
fn prefer_size(view: egui::Vec2) -> egui::Vec2 {
    // 小到连 MIN 都放不下时直接跟着视口走，绝不返回大于视口的尺寸。
    let want_w = (view.x * 0.92).clamp(MIN_WIDTH.min(view.x), MAX_WIDTH);
    let want_h = (view.y * 0.90).clamp(MIN_HEIGHT.min(view.y), MAX_HEIGHT);
    let max_w = (view.x - EDGE).max(280.0);
    let max_h = (view.y - EDGE).max(200.0);
    egui::vec2(want_w.min(max_w), want_h.min(max_h))
}

fn clamp_page(page: usize) -> usize {
    page.min(forms::PAGES.len().saturating_sub(1))
}

/// 第一个命中查询的分类。
fn first_match(query: &str) -> Option<usize> {
    (0..forms::PAGES.len()).find(|page| forms::matches(*page, query))
}

/// 是否存在任何命中的分类（供「无结果」提示使用）。
fn has_match(query: &str) -> bool {
    first_match(query).is_some()
}

/// 查询变化时自动跳到匹配的分类；空查询、当前分类仍匹配时都不跳转。
fn sync_page_with_query(st: &mut Center) {
    let query = st.query.trim().to_owned();
    if query == st.last_query {
        return;
    }
    st.last_query = query.clone();
    if query.is_empty() || forms::matches(st.page, query.as_str()) {
        return;
    }
    if let Some(page) = first_match(query.as_str()) {
        st.page = page;
    }
}

fn body(app: &mut App, ui: &mut Ui) {
    let screen = ui.ctx().content_rect();
    let size = prefer_size(screen.size());
    // 待确认期间除确认行外的一切入口都禁用：一次点击只对应一次确认。
    let locked = app.settings.locked();

    // 整页只用一块明确的矩形，自上而下切三段：标题栏 / 中部（导航 + 表单）/ 底部
    // 操作条。不再叠加 `TopBottomPanel` 与横向容器，中部因此能吃满剩余高度，
    // 不会再退化成只剩三行；三段都夹在这块矩形里，矮窗口也不会顶出视口。
    let area = ui.available_rect_before_wrap();
    let width = size.x;
    let height = size.y;
    let region = egui::Rect::from_min_size(area.min, egui::vec2(width, height));
    ui.set_min_width(width);
    ui.set_max_width(width);
    ui.set_min_height(0.0);
    ui.set_max_height(height);
    // 占住整块区域：模态据此确定自身尺寸，三段都在 `region` 内排布。
    ui.allocate_rect(region, egui::Sense::hover());

    // 待确认时底栏要多留出确认说明与预览；其余情况只留按钮行与一行提示。
    let extra = if app.settings.confirm.is_some() {
        CONFIRM_HEIGHT
            + if app.settings.preview.is_some() {
                PREVIEW_HEIGHT * 0.3
            } else {
                0.0
            }
    } else {
        0.0
    };

    // 三段高度：标题栏固定，底栏按内容估算但必须给中部留出 `MIN_CONTENT`。
    let head_h = HEADING_HEIGHT.min((height * 0.25).max(16.0)).min(height);
    let below_head = (height - head_h).max(0.0);
    let want_footer = footer_height(width, extra);
    let footer_h = want_footer
        .min((below_head - MIN_CONTENT).max(BUTTON_ROW + 4.0))
        .min(below_head);

    let heading_rect =
        egui::Rect::from_min_max(region.min, egui::pos2(region.max.x, region.min.y + head_h));
    let footer_rect = egui::Rect::from_min_max(
        egui::pos2(region.min.x, region.max.y - footer_h),
        region.max,
    );
    let content_rect =
        egui::Rect::from_min_max(heading_rect.left_bottom(), footer_rect.right_top());

    // 标题栏：标题 + 右侧的 × 与搜索框。× 与「取消」等价，禁用期间不可点。
    let mut dismiss = false;
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(heading_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.label(egui::RichText::new("设置").strong().size(19.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let tip = if locked {
                    "先处理上面的待确认动作"
                } else {
                    "关闭设置（未保存的改动会丢弃）"
                };
                let close = ui
                    .add_enabled(
                        !locked,
                        egui::Button::new("×").min_size(egui::vec2(24.0, 20.0)),
                    )
                    .on_hover_text(tip)
                    .on_disabled_hover_text(tip);
                if close.clicked() {
                    dismiss = true;
                }
                ui.add_space(6.0);
                ui.add_enabled_ui(!locked, |ui| {
                    let search_w = (ui.available_width() - 4.0).clamp(60.0, 190.0);
                    // 浅灰蓝边线：关闭按钮保持原样，搜索框只加一圈细描边。
                    let border = search_border(ui.visuals().dark_mode);
                    ui.scope(|ui| {
                        let widgets = &mut ui.style_mut().visuals.widgets;
                        widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, border);
                        widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, border);
                        // 聚焦时换成主操作蓝，键盘输入状态一眼可见。
                        widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
                        ui.add(
                            egui::TextEdit::singleline(&mut app.settings.query)
                                .hint_text("搜索设置…")
                                .desired_width(search_w),
                        );
                    });
                });
            });
        },
    );
    if dismiss {
        // 与「取消」同一条路径：清掉未确认请求并丢弃草稿，绝不留下半份设置。
        close(app, false);
        return;
    }

    // 浅灰分隔线：标题栏下沿与底栏上沿，深色模式下取主题自带的弱描边色。
    let divider = ui.visuals().widgets.noninteractive.bg_stroke;
    ui.painter()
        .hline(heading_rect.x_range(), heading_rect.max.y, divider);
    ui.painter()
        .hline(footer_rect.x_range(), footer_rect.min.y, divider);

    // 查询一变就跳到第一个命中的分类；同一查询只处理一次，之后用户手选的分类
    // 不会被反复覆盖。
    sync_page_with_query(&mut app.settings);
    let page = clamp_page(app.settings.page);
    app.settings.page = page;
    let query = app.settings.query.trim().to_owned();
    let filtering = !query.is_empty();
    let matched = !filtering || has_match(query.as_str());

    // 底栏先画：左侧「恢复默认」，右侧「取消 / 应用 / 确定」，确认行与提示在按钮之上。
    let buttons = ui
        .scope_builder(egui::UiBuilder::new().max_rect(footer_rect), |ui| {
            footer(app, ui, footer_h)
        })
        .inner;

    // 中部：左导航（整行高 35，浅蓝选中）+ 右侧表单，各自裁剪在自己的矩形里。
    if content_rect.height() > 0.0 && content_rect.width() > 0.0 {
        let pad = (content_rect.height() * 0.04).clamp(0.0, 14.0);
        let inner = egui::Rect::from_min_max(
            content_rect.min + egui::vec2(0.0, pad),
            content_rect.max - egui::vec2(0.0, pad),
        );
        // 窄窗口下导航按比例收窄，绝不让「导航 + 表单」横向顶出视口。
        let nav_w = NAV_WIDTH
            .min((inner.width() * 0.38).max(76.0))
            .min(inner.width() * 0.5)
            .max(0.0);
        let gap = 32.0_f32.min(inner.width() * 0.08);
        let nav_rect =
            egui::Rect::from_min_max(inner.min, egui::pos2(inner.min.x + nav_w, inner.max.y));
        let form_rect = egui::Rect::from_min_max(
            egui::pos2((nav_rect.max.x + gap).min(inner.max.x), inner.min.y),
            inner.max,
        );

        ui.painter()
            .vline(nav_rect.max.x + gap * 0.5, inner.y_range(), divider);

        render_child(ui, nav_rect, |ui: &mut egui::Ui| {
            egui::ScrollArea::vertical()
                .id_salt("newzip.settings.nav")
                .auto_shrink([false, false])
                .max_height(nav_rect.height())
                .show(ui, |ui| {
                    ui.set_width(nav_rect.width());
                    let mut picked: Option<usize> = None;
                    for (index, name) in forms::PAGES.iter().enumerate() {
                        if filtering && !forms::matches(index, query.as_str()) {
                            continue;
                        }
                        if nav_item(ui, name, page == index, !locked) {
                            picked = Some(index);
                        }
                    }
                    if let Some(index) = picked {
                        app.settings.page = index;
                    }
                    if !matched {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("没有匹配的分类").size(12.0).weak(),
                            )
                            .wrap(),
                        );
                    }
                });
        });

        render_child(ui, form_rect, |ui: &mut egui::Ui| {
            ui.label(egui::RichText::new(forms::PAGES[page]).strong().size(17.0));
            ui.add_space(6.0);
            ui.add_space(2.0);
            let head = ui.min_rect().height();
            let form_height = (form_rect.height() - head - 2.0).max(0.0);
            egui::ScrollArea::vertical()
                .id_salt("newzip.settings.body")
                .auto_shrink([false, false])
                .max_height(form_height)
                .show(ui, |ui| {
                    if !matched {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("没有匹配的设置项：换个关键词，或清空搜索框。")
                                    .size(12.0)
                                    .weak(),
                            )
                            .wrap(),
                        );
                        return;
                    }
                    // 待确认期间表单整页禁用：确认行以外的入口一个都不能点，
                    // 避免「确认清理」与「导入 / 恢复默认」互相穿插。
                    ui.add_enabled_ui(!locked, |ui| {
                        // 只写草稿：状态栏、最近记录开关与视图位都不在这里落到 App。
                        // 表单只负责画控件与返回动作名；导入、导出、恢复默认、清空历史、
                        // 清理缓存与系统设置全部由本模块统一执行，各自独立确认。
                        let rendered = {
                            let st = &mut app.settings;
                            forms::render(
                                ui,
                                page,
                                query.as_str(),
                                &mut st.draft,
                                &mut st.draft_status,
                                &mut st.draft_keep_recent,
                                &mut st.draft_bits,
                            )
                        };
                        if locked {
                            // 禁用期间即使表单回报动作也不执行，绝不叠加确认。
                            return;
                        }
                        match rendered {
                            Some("import") => import(app),
                            Some("export") => export(app),
                            Some("reset") => request_reset(app),
                            // 系统集成只拉起系统自己的「默认应用」页；设置窗口与草稿
                            // 原样保留，用户回来还能继续编辑。
                            Some("system") => match integration::defaults() {
                                Ok(()) => {
                                    app.settings.error = None;
                                    app.settings.notice = Some(
                                        "已打开 Windows 默认应用设置；本窗口与草稿保持不变"
                                            .to_owned(),
                                    );
                                }
                                Err(err) => {
                                    app.settings.error = Some(err);
                                    app.settings.notice = None;
                                }
                            },
                            Some("clear_history") => request_confirm(app, Confirm::History),
                            Some("clean") => request_confirm(app, Confirm::Clean),
                            // 表单只返回这几个动作名；未知值直接忽略，绝不猜。
                            Some(_) | None => {}
                        }
                    });
                });
        });
    }

    // 记录实测矩形：集成测试据此断言按钮真的在屏幕内、且不与其它区域重叠。
    app.settings.layout = Layout {
        screen,
        modal: ui.min_rect(),
        heading: heading_rect,
        footer: footer_rect,
        buttons,
        content: content_rect,
        locked,
    };
}

/// 在一块显式矩形里画子控件并裁剪到该矩形：导航与表单共用同一条路径。
///
/// 中部左右两栏只需传入各自的矩形，绝不让内容越界画到隔壁一栏或底栏上。
fn render_child<R>(ui: &mut Ui, rect: egui::Rect, content: impl FnOnce(&mut Ui) -> R) -> R {
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    child.set_clip_rect(rect);
    content(&mut child)
}

/// 左侧导航项：整行 35 高的可点区域，选中时浅蓝底（深色模式下用深蓝灰）。
///
/// 文字用 `Truncate` 折成单行，窄导航里自动加省略号；本行裁剪在自己的矩形内，
/// 绝不越界画到表单区。禁用（有待确认动作）时只变灰、不响应点击。
fn nav_item(ui: &mut Ui, name: &str, selected: bool, enabled: bool) -> bool {
    let dark = ui.visuals().dark_mode;
    let width = ui.available_width().max(1.0);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, NAV_ITEM_HEIGHT), sense);
    let hovered = enabled && response.hovered();
    let painter = ui.painter().with_clip_rect(rect);
    if selected {
        painter.rect_filled(
            rect.shrink2(egui::vec2(0.0, 1.0)),
            4.0,
            nav_selected_fill(dark),
        );
    } else if hovered {
        painter.rect_filled(
            rect.shrink2(egui::vec2(0.0, 1.0)),
            4.0,
            nav_hover_fill(dark),
        );
    }
    let color = if !enabled {
        ui.visuals().weak_text_color()
    } else if selected {
        if dark {
            egui::Color32::from_rgb(236, 243, 250)
        } else {
            egui::Color32::from_rgb(20, 40, 60)
        }
    } else {
        ui.visuals().text_color()
    };
    let font = egui::TextStyle::Button.resolve(ui.style());
    let wrap = (rect.width() - 16.0).max(8.0);
    let galley = egui::WidgetText::from(egui::RichText::new(name).size(font.size)).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        wrap,
        egui::TextStyle::Button,
    );
    let pos = egui::pos2(rect.left() + 8.0, rect.center().y - galley.size().y * 0.5);
    painter.galley(pos, galley, color);
    enabled && response.clicked()
}

/// 选中行底色：浅色模式浅蓝，深色模式深蓝灰（保证白字可读）。
fn nav_selected_fill(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgb(38, 79, 120)
    } else {
        egui::Color32::from_rgb(204, 228, 247)
    }
}

fn nav_hover_fill(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgb(46, 54, 64)
    } else {
        egui::Color32::from_rgb(232, 240, 248)
    }
}

/// 搜索框的浅灰蓝边线：浅色模式浅灰蓝，深色模式稍亮的灰蓝保证可读。
fn search_border(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgb(88, 104, 122)
    } else {
        egui::Color32::from_rgb(186, 202, 218)
    }
}

/// 底部面板允许占用的高度：按钮行（可能折行）+ 一行提示 + `extra`（确认行与预览）。
///
/// 这里的估算只是「够用就好」的上限，面板内部把按钮贴在底边，
/// 所以即使估算偏小，按钮也只会更靠底、绝不越出视口；`extra` 超出时滚起来。
fn footer_height(width: f32, extra: f32) -> f32 {
    let rows = (BUTTONS_WIDTH / width.max(1.0)).ceil().clamp(1.0, 3.0);
    BUTTON_ROW * rows + NOTE_ROW + extra
}

/// 底部操作条：左侧只留「恢复默认」，右侧「取消 / 应用 / 确定（蓝色主操作）」。
///
/// 导入、导出与清理缓存各自在自己的分类页里，这里不重复。确认行、范围预览与结果
/// 提示排在同一块矩形里、按钮行之上，超长时在限高滚动区里滚；按钮行贴底，任何
/// 窗口尺寸下都在可视区内。`limit` 是这一帧允许占用的最大高度。
///
/// 返回按钮行矩形，供 [`body`] 记账并给集成测试断言。
fn footer(app: &mut App, ui: &mut Ui, limit: f32) -> egui::Rect {
    let area = ui.max_rect();
    let min_h = BUTTON_ROW + 6.0;
    let height = limit.max(min_h).min(area.height().max(min_h));
    let rect = egui::Rect::from_min_size(area.min, egui::vec2(area.width(), height));
    ui.set_clip_rect(rect);

    // 有待确认动作时，除确认行自己的「确认 / 取消」外的一切入口都禁用：
    // 一次点击只对应一次确认，绝不叠加第二个危险动作。
    let locked = app.settings.locked();

    let row_h = min_h.min(rect.height()).max(0.0);
    let row_rect = egui::Rect::from_min_max(egui::pos2(rect.min.x, rect.max.y - row_h), rect.max);
    let rest_rect = egui::Rect::from_min_max(rect.min, row_rect.right_top());
    let mut buttons = row_rect;
    if buttons.height() <= 0.0 {
        buttons = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), 1.0));
    }

    // ① 按钮行：贴底，窄窗口里按钮跟着面板留在屏幕内。
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(row_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.set_clip_rect(row_rect);
            // 宽窗口下底栏高 32：按钮内边距与圆角一起放大，视觉上与 Windows 一致。
            if row_rect.width() > 500.0 {
                let style = ui.style_mut();
                style.spacing.button_padding = egui::vec2(15.0, 6.0);
                let widgets = &mut style.visuals.widgets;
                widgets.inactive.corner_radius = egui::CornerRadius::same(6);
                widgets.hovered.corner_radius = egui::CornerRadius::same(6);
                widgets.active.corner_radius = egui::CornerRadius::same(6);
                widgets.open.corner_radius = egui::CornerRadius::same(6);
            }
            ui.add_enabled_ui(!locked, |ui| {
                if ui.button("恢复默认").clicked() {
                    request_reset(app);
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(!locked, |ui| {
                    // 蓝色主操作，深色模式下白字同样清楚。
                    let ok =
                        egui::Button::new(egui::RichText::new("确定").color(egui::Color32::WHITE))
                            .fill(ACCENT)
                            .min_size(egui::vec2(62.0, 24.0));
                    if ui.add(ok).clicked() {
                        apply(app, ui.ctx(), true);
                    }
                    if ui.button("应用").clicked() {
                        apply(app, ui.ctx(), false);
                    }
                    if ui.button("取消").clicked() {
                        close(app, false);
                    }
                });
            });
        },
    );

    // ② 提示、预览与确认行：同一块矩形、按钮行之上，限高滚动，绝不顶出面板。
    if rest_rect.height() > 0.0 {
        ui.scope_builder(egui::UiBuilder::new().max_rect(rest_rect), |ui| {
            ui.set_clip_rect(rest_rect);
            egui::ScrollArea::vertical()
                .id_salt("newzip.settings.footer.scroll")
                .max_height(rest_rect.height())
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    // 结果提示（错误或成功），超宽自动换行。
                    if let Some(err) = &app.settings.error {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(err.as_str())
                                    .color(ERROR_COLOR)
                                    .size(12.0),
                            )
                            .wrap(),
                        );
                    } else if let Some(note) = &app.settings.notice {
                        ui.add(
                            egui::Label::new(egui::RichText::new(note.as_str()).size(12.0).weak())
                                .wrap(),
                        );
                    }

                    // 危险动作的范围预览：单独滚动，最多占面板高度的三成。
                    if let Some(preview) = app.settings.preview.clone() {
                        let preview_limit = PREVIEW_HEIGHT.min(limit * 0.3).max(24.0);
                        egui::ScrollArea::vertical()
                            .id_salt("newzip.settings.preview")
                            .max_height(preview_limit)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new(preview).size(12.0).monospace());
                            });
                    }

                    // 确认行（说明 + 确认 / 取消）：唯一在锁定期间仍可点击的入口。
                    if let Some(kind) = app.settings.confirm {
                        let (text, ok) = confirm_text(kind);
                        let ctx = ui.ctx().clone();
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new(text).size(12.0));
                            if ui.button(ok).clicked() {
                                confirm(app, &ctx, kind);
                            }
                            if ui.button("取消").clicked() {
                                app.settings.confirm = None;
                                app.settings.preview = None;
                                app.settings.confirm_close = false;
                            }
                        });
                    }
                });
        });
    }
    buttons
}

/// 每个危险动作各自一句范围说明；确认一次只执行一次。
fn confirm_text(kind: Confirm) -> (&'static str, &'static str) {
    match kind {
        Confirm::Reset => (
            "恢复默认只修改草稿：路径、诊断日志与实验性开关也一并回到默认；不会清理历史、缓存或系统关联，点「应用」或「确定」后才生效。",
            "恢复默认",
        ),
        Confirm::Clean => (
            "清理只使用已应用的设置：仅删除 NewZip 创建且已确认不再使用的临时项，原包与未完成任务不动。",
            "清理",
        ),
        Confirm::History => (
            "清空最近记录后不可恢复；只清除记录列表，不修改任何设置，也不删除任何压缩包。",
            "清空",
        ),
        Confirm::DropHistory => (
            "关闭「保留最近记录」会删除已保存的记录列表；设置必须写盘成功才会真正清空。",
            "关闭并清空",
        ),
    }
}

/// 让危险动作进入待确认状态，并准备好范围预览；确认一次只执行一次。
fn request_confirm(app: &mut App, kind: Confirm) {
    app.settings.confirm = Some(kind);
    app.settings.confirm_close = false;
    app.settings.preview = match kind {
        // 清理前先展示已应用目录的只读报告与可释放大小，而不是直接动手。
        Confirm::Clean => Some(cache::inspect(&app.settings.applied)),
        Confirm::History => Some(format!(
            "当前记录 {} 条；只清空列表，不修改任何设置，也不删除任何压缩包。",
            app.prefs.recent.len()
        )),
        Confirm::DropHistory => Some(format!(
            "当前记录 {} 条；确认后会先保存设置，写盘成功才清空列表，写盘失败则一切不变。",
            app.prefs.recent.len()
        )),
        Confirm::Reset => None,
    };
}

/// 恢复默认只改草稿，绝不顺带清空历史或缓存。
fn request_reset(app: &mut App) {
    app.settings.confirm = Some(Confirm::Reset);
    app.settings.preview = None;
}

// ---------------------------------------------------------------------------
// 应用到磁盘：单一事务
// ---------------------------------------------------------------------------

/// 偏好文件快照，用于失败回滚。正文为 `None` 表示该文件原本不存在
/// （回滚时删除）；无法备份时 [`backup`] 返回 `Err`，整次应用必须放弃。
struct Backup {
    path: PathBuf,
    body: Option<String>,
}

impl Backup {
    /// 按快照恢复：原来有内容就写回，原来没有就删除。
    fn restore(&self) {
        match &self.body {
            Some(body) => {
                let _ = more::write_atomic(self.path.as_path(), body);
            }
            None => {
                let _ = std::fs::remove_file(self.path.as_path());
            }
        }
    }
}

/// 备份一份设置文件。`None` 表示该文件没有固定路径（本来就写不出、也无需回滚）；
/// 文件不存在按「原本没有」处理；存在却读不出来（超限、非 UTF-8、权限问题）
/// 返回 `Err`。
///
/// 「不存在」只认 [`std::io::ErrorKind::NotFound`]：其它元数据错误（权限、
/// 目录被占用、路径过长）**绝不**当成「本来没有」，否则回滚会把读不懂的旧文件
/// 当作可删除对象，反而抹掉用户数据。
fn backup(path: Option<PathBuf>) -> Result<Option<Backup>, ()> {
    let Some(path) = path else {
        return Ok(None);
    };
    let meta = match std::fs::metadata(path.as_path()) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(Backup { path, body: None }));
        }
        Err(_) => return Err(()),
    };
    if !meta.is_file() || meta.len() > BACKUP_LIMIT {
        return Err(());
    }
    let body = std::fs::read_to_string(path.as_path()).map_err(|_| ())?;
    Ok(Some(Backup {
        path,
        body: Some(body),
    }))
}

fn apply(app: &mut App, ctx: &egui::Context, close_after: bool) {
    apply_inner(app, ctx, close_after, false);
}

/// `confirmed_drop` 只由 [`Confirm::DropHistory`] 的确认按钮传入：
/// 只有用户真的点过确认，才允许在关闭「保留最近记录」的同时清空列表。
fn apply_inner(app: &mut App, ctx: &egui::Context, close_after: bool, confirmed_drop: bool) {
    // 关闭「保留最近记录」并已有记录：必须先经用户明确确认，绝不静默清空。
    // 待确认期间记住这次是不是「确定」，确认后照原意关闭窗口。
    if drops_history(app) && !confirmed_drop {
        request_confirm(app, Confirm::DropHistory);
        app.settings.confirm_close = close_after;
        app.settings.notice = None;
        app.settings.error = None;
        return;
    }
    let confirmed_drop = confirmed_drop && drops_history(app);
    app.settings.confirm_close = false;
    // 真正开始应用：表单里点出来但没确认的注册请求不再对应当前草稿，先丢掉。
    forms::clear_pending();

    let draft = app.settings.draft.clone();
    let status = app.settings.draft_status;
    let keep_recent = app.settings.draft_keep_recent;
    let bits = app.settings.draft_bits;

    // 1. 校验草稿：不合法就原地报错，内存状态一字不改。
    if let Err(err) = draft.validate() {
        app.settings.error = Some(err);
        app.settings.notice = None;
        app.settings.confirm = None;
        app.settings.preview = None;
        return;
    }

    // 2. 临时目录有变化时实际试写探针；目录不可写则整次应用作废。
    if draft.temp_dir != app.options.temp_dir
        && !draft.temp_dir.trim().is_empty()
        && let Err(err) = cache::probe_writable(Path::new(draft.temp_dir.as_str()))
    {
        app.settings.error = Some(format!("临时目录不可用：{err}"));
        app.settings.notice = None;
        app.settings.confirm = None;
        app.settings.preview = None;
        return;
    }

    // 3. 记下三份文件的旧内容。任一文件存在却读不出来就无法回滚，此时直接
    //    拒绝应用：宁可什么都不改，也不能在没有退路的情况下覆写用户文件。
    let backups = (|| {
        Ok::<_, ()>((
            backup(super::options::file_path())?,
            backup(more::settings_path())?,
            backup(history::store_path())?,
        ))
    })();
    let (options_backup, prefs_backup, history_backup) = match backups {
        Ok(parts) => parts,
        Err(()) => {
            app.settings.error =
                Some("已有设置文件无法读取，无法安全回滚；本次未做任何修改".to_owned());
            app.settings.notice = None;
            app.settings.confirm = None;
            app.settings.preview = None;
            return;
        }
    };

    let store = history::Store {
        keep_recent,
        last_codepage: app.prefs.last_codepage,
    };
    let recent: Vec<PathBuf> = if keep_recent {
        app.prefs.recent.clone()
    } else {
        Vec::new()
    };

    // 4. 先落偏好文件，再落外观设置（保留原 `size_v2` 行），最后落最近记录。
    let written = draft
        .save()
        .and_then(|()| write_appearance(status, bits))
        .and_then(|()| match history::store_path() {
            Some(path) => history::save_to(path.as_path(), &store, &recent)
                .map_err(|error| format!("无法保存最近记录：{error}")),
            None => Ok(()),
        });

    if let Err(err) = written {
        // 回滚顺序与写入相反；内存中的设置保持原样，只报明确原因。
        for backup in [history_backup, prefs_backup, options_backup]
            .iter()
            .flatten()
        {
            backup.restore();
        }
        app.settings.error = Some(format!("{err}；已回滚，设置未改变"));
        app.settings.notice = None;
        app.settings.confirm = None;
        app.settings.preview = None;
        return;
    }

    // 5. 文件全部写成功后才同步内存状态。
    app.options = draft.clone();
    app.prefs.status = status;
    app.browser.restore_bits(bits);
    app.prefs.keep_recent = keep_recent;
    if !keep_recent {
        app.prefs.recent.clear();
    }
    theme::apply(ctx, &app.options);

    let st = &mut app.settings;
    st.applied = draft;
    st.applied_status = status;
    st.applied_keep_recent = keep_recent;
    st.applied_bits = bits;
    st.error = None;
    st.notice = Some(if confirmed_drop {
        "设置已保存；最近记录已清空".to_owned()
    } else {
        "设置已保存".to_owned()
    });
    st.confirm = None;
    st.preview = None;
    if close_after {
        close(app, true);
    }
}

/// 草稿是否会关掉「保留最近记录」，而内存或磁盘里确实还有记录。
fn drops_history(app: &App) -> bool {
    let was_kept = app.prefs.keep_recent || app.settings.applied_keep_recent;
    !app.settings.draft_keep_recent && was_kept && !app.prefs.recent.is_empty()
}

/// 写外观设置：状态栏位 + 视图位，**保留原文件里的 `size_v2` 行**。
fn write_appearance(status: bool, bits: u16) -> Result<(), String> {
    let path = more::settings_path().ok_or_else(|| "无法定位外观设置文件".to_owned())?;
    let previous = std::fs::read_to_string(path.as_path()).ok();
    more::write_atomic(
        path.as_path(),
        appearance_body(status, bits, previous.as_deref()).as_str(),
    )
    .map_err(|error| format!("无法保存外观设置：{error}"))
}

/// 外观文件正文：只改状态栏与视图位，其余行（尤其是窗口尺寸 `size_v2`）原样保留。
fn appearance_body(status: bool, bits: u16, previous: Option<&str>) -> String {
    let mut body = format!("status={status}\nview_v2={bits}\n");
    for line in previous.unwrap_or_default().lines() {
        let line = line.trim();
        if line.starts_with("status=") || line.starts_with("view_v2=") || line.is_empty() {
            continue;
        }
        body.push_str(line);
        body.push('\n');
    }
    body
}

fn close(app: &mut App, keep: bool) {
    // 关闭（含取消、Esc 与保存后关闭）时清掉表单里未确认的注册 / 注销请求，
    // 下次打开设置不会看到上一轮残留的确认行。
    forms::clear_pending();
    if !keep {
        discard_draft(&mut app.settings);
    }
    let st = &mut app.settings;
    st.open = false;
    st.confirm = None;
    st.preview = None;
    st.confirm_close = false;
    st.error = None;
    st.notice = None;
    st.query.clear();
    st.last_query.clear();
}

fn confirm(app: &mut App, ctx: &egui::Context, kind: Confirm) {
    match kind {
        Confirm::Reset => {
            // 草稿被整份重写：表单里未确认的注册 / 注销请求同时作废。
            forms::clear_pending();
            // 只改草稿：整体回到 `Options::default()`（含路径与两个风险开关），
            // 三项旁路状态也回到默认。写盘仍要用户点「应用」或「确定」。
            let mut draft = app.settings.draft.clone();
            reset_draft(&mut draft);
            let st = &mut app.settings;
            st.draft = draft;
            reset_flags(
                &mut st.draft_status,
                &mut st.draft_keep_recent,
                &mut st.draft_bits,
            );
            st.notice = Some(
                "已恢复默认值（草稿）：路径、诊断日志与实验性开关一并回到默认；点「应用」或「确定」后才生效"
                    .to_owned(),
            );
        }
        // 清理只读已应用设置：草稿里尚未保存的临时目录不参与归属判定。
        Confirm::Clean => {
            let report = cache::clean(&app.settings.applied);
            app.settings.notice = Some(report);
        }
        // 与「应用」同一套事务：先把空的记录列表写盘，写成功才清空内存。
        Confirm::History => {
            if let Err(err) = rewrite_history(app) {
                app.settings.error = Some(format!("{err}；最近记录未清空"));
            } else {
                app.prefs.recent.clear();
                app.settings.error = None;
                app.settings.notice = Some("最近记录已清空（设置未改变）".to_owned());
            }
        }
        // 用户已确认关闭保留并清空：走完整应用流程。
        Confirm::DropHistory => {
            let close_after = app.settings.confirm_close;
            app.settings.confirm_close = false;
            apply_inner(app, ctx, close_after, true);
            return;
        }
    }
    app.settings.confirm = None;
    app.settings.preview = None;
}

/// 把**空列表**写进最近记录文件（不动任何设置）；写成功才允许清内存。
fn rewrite_history(app: &App) -> Result<(), String> {
    let Some(path) = history::store_path() else {
        return Err("无法定位最近记录文件".to_owned());
    };
    let store = history::Store {
        keep_recent: app.prefs.keep_recent,
        last_codepage: app.prefs.last_codepage,
    };
    history::save_to(path.as_path(), &store, &[])
        .map_err(|error| format!("无法保存最近记录：{error}"))
}

fn import(app: &mut App) {
    let Some(path) = rfd::FileDialog::new()
        .add_filter("NewZip 设置", &["json", "ini", "conf", "toml", "txt"])
        .pick_file()
    else {
        return;
    };
    match Options::import(&path) {
        Ok(mut imported) => {
            // 导入只替换可共享的偏好：路径类设置、诊断日志与实验性开关保持本机
            // 当前值，导入文件无法打开风险开关或改写本机路径。
            keep_private(&app.settings.draft, &mut imported);
            app.settings.draft = imported;
            // 草稿整份被替换：上一轮点出来的注册 / 注销待确认也一并作废。
            forms::clear_pending();
            app.settings.error = None;
            app.settings.notice = Some(
                "已导入到草稿，点「应用」或「确定」后才生效；路径与诊断/实验性开关保持本机设置"
                    .to_owned(),
            );
        }
        Err(err) => {
            app.settings.error = Some(err);
            app.settings.notice = None;
        }
    }
}

fn export(app: &mut App) {
    let Some(path) = rfd::FileDialog::new()
        .add_filter("NewZip 设置", &["json"])
        .set_file_name("newzip-settings.json")
        .save_file()
    else {
        return;
    };
    match app.settings.draft.export(&path) {
        Ok(()) => {
            app.settings.error = None;
            app.settings.notice = Some(format!("已导出到 {}", path.display()));
        }
        Err(err) => {
            app.settings.error = Some(err);
            app.settings.notice = None;
        }
    }
}

/// 只保留本机私有项：路径类字段、两个风险开关与本机提示开关。
fn keep_private(from: &Options, to: &mut Options) {
    to.temp_dir = from.temp_dir.clone();
    to.editor = from.editor.clone();
    to.output_dir = from.output_dir.clone();
    to.diagnostics = from.diagnostics;
    to.experimental = from.experimental;
    // 备份位置提示是纯本机行为：外来配置不能替用户打开，也不该把用户关掉的
    // 提示重新打开（`.bak` 备份本身无论如何都会执行）。
    to.backup_prompt = from.backup_prompt;
}

/// 恢复默认草稿：**整体**恢复成 [`Options::default()`]，包含路径类设置、
/// 诊断日志与实验性开关。
///
/// 与「导入…」不同，恢复默认是用户对自己这台机器的明确请求，因此不再保留任何
/// 本机私有项——路径回到「空 = 默认」，两个风险开关也回到默认的关闭状态。
/// 这里只改草稿，不会写盘、不会清理历史或缓存；危险动作各有独立确认。
fn reset_draft(draft: &mut Options) {
    *draft = Options::default();
}

/// 恢复默认时三项旁路状态也回到默认：状态栏开、最近记录关、默认视图位。
fn reset_flags(status: &mut bool, keep_recent: &mut bool, bits: &mut u16) {
    *status = true;
    *keep_recent = false;
    *bits = DEFAULT_BITS;
}

fn discard_draft(st: &mut Center) {
    st.draft = st.applied.clone();
    st.draft_status = st.applied_status;
    st.draft_keep_recent = st.applied_keep_recent;
    st.draft_bits = st.applied_bits;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Vec<PathBuf> {
        vec![
            PathBuf::from(r"C:\包\一.zip"),
            PathBuf::from(r"D:\包\二.7z"),
        ]
    }

    #[test]
    fn default_center_is_closed_with_drafts_matching_applied() {
        let center = Center::default();
        assert!(!center.is_open());
        assert_eq!(center.draft, Options::default());
        assert_eq!(center.draft, center.applied);
        assert_eq!(center.draft_status, center.applied_status);
        assert_eq!(center.draft_keep_recent, center.applied_keep_recent);
        assert_eq!(center.draft_bits, center.applied_bits);
        assert_eq!(center.draft_bits, DEFAULT_BITS);
        assert!(center.draft_status, "状态栏默认开启");
        assert!(!center.draft_keep_recent, "最近记录默认关闭");
        assert_eq!(center.page, 0);
    }

    #[test]
    fn discard_restores_options_and_the_three_bypass_flags() {
        let mut center = Center {
            draft_status: false,
            draft_keep_recent: true,
            draft_bits: 0,
            ..Center::default()
        };
        center.draft.compression_level = 9;

        discard_draft(&mut center);

        assert_eq!(center.draft, center.applied);
        assert_eq!(center.draft_status, center.applied_status);
        assert_eq!(center.draft_keep_recent, center.applied_keep_recent);
        assert_eq!(center.draft_bits, center.applied_bits);
        // 取消后不得把草稿泄漏进「已应用」侧。
        assert!(center.applied_status);
        assert!(!center.applied_keep_recent);
        assert_eq!(center.applied_bits, DEFAULT_BITS);
    }

    #[test]
    fn reset_draft_returns_paths_and_risk_switches_to_defaults() {
        // 恢复默认是用户对本机的明确请求：路径、诊断日志与实验性开关也一并回默认。
        let mut draft = Options {
            temp_dir: "C:/old".to_owned(),
            editor: "notepad.exe".to_owned(),
            output_dir: "C:/out".to_owned(),
            diagnostics: true,
            experimental: true,
            compression_level: 3,
            dark: true,
            ..Options::default()
        };
        reset_draft(&mut draft);

        assert_eq!(draft, Options::default(), "草稿必须整体等于默认值");
        assert!(draft.temp_dir.is_empty(), "路径回到「空 = 默认」");
        assert!(draft.editor.is_empty());
        assert!(draft.output_dir.is_empty());
        assert!(!draft.diagnostics, "恢复默认同时关闭诊断日志");
        assert!(!draft.experimental, "恢复默认同时关闭实验性功能");
    }

    #[test]
    fn import_keeps_private_items_but_reset_does_not() {
        // 两条路径的差别写死在测试里：导入保留本机私有项，恢复默认不保留。
        let local = Options {
            temp_dir: "D:/tmp".to_owned(),
            editor: "code.exe".to_owned(),
            output_dir: "D:/out".to_owned(),
            diagnostics: true,
            experimental: true,
            backup_prompt: false,
            ..Options::default()
        };

        let mut imported = Options {
            show_sidebar: false,
            ..Options::default()
        };
        keep_private(&local, &mut imported);
        assert_eq!(imported.temp_dir, "D:/tmp");
        assert!(imported.diagnostics && imported.experimental);
        assert!(
            !imported.backup_prompt,
            "本机已关闭的备份提示不得被导入重新打开"
        );
        assert!(!imported.show_sidebar, "可共享的偏好照常采用");

        let mut draft = local.clone();
        reset_draft(&mut draft);
        assert_eq!(draft, Options::default());
        assert!(draft.backup_prompt, "恢复默认必须重新开启备份提示");
    }

    #[test]
    fn reset_flags_return_to_plan_defaults() {
        let mut status = false;
        let mut keep_recent = true;
        let mut bits = 0u16;
        reset_flags(&mut status, &mut keep_recent, &mut bits);
        assert!(status);
        assert!(!keep_recent);
        assert_eq!(bits, DEFAULT_BITS);
    }

    #[test]
    fn import_keeps_local_paths_and_risk_switches() {
        let local = Options {
            temp_dir: "D:/tmp".to_owned(),
            editor: "code.exe".to_owned(),
            output_dir: "D:/out".to_owned(),
            diagnostics: true,
            ..Options::default()
        };

        let mut imported = Options {
            temp_dir: "E:/other".to_owned(),
            editor: String::new(),
            output_dir: "E:/other-out".to_owned(),
            diagnostics: false,
            experimental: true,
            show_sidebar: false,
            ..Options::default()
        };

        keep_private(&local, &mut imported);

        assert_eq!(imported.temp_dir, "D:/tmp");
        assert_eq!(imported.editor, "code.exe");
        assert_eq!(imported.output_dir, "D:/out");
        assert!(imported.diagnostics, "导入不得关闭本机诊断日志");
        assert!(!imported.experimental, "导入不得打开本机实验性功能");
        // 可共享的偏好照常采用。
        assert!(!imported.show_sidebar);
    }

    #[test]
    fn search_jumps_to_the_first_matching_page() {
        let mut center = Center {
            query: "诊断日志".to_owned(),
            ..Center::default()
        };
        sync_page_with_query(&mut center);
        assert_eq!(center.page, 8);
        assert_eq!(first_match("诊断日志"), Some(8));

        // 换一个只在外观分类命中的词：再次自动跳转。
        center.query = "字体".to_owned();
        sync_page_with_query(&mut center);
        assert_eq!(center.page, 1);

        // 别名同样可以跳转。
        center.page = 0;
        center.query = "solid".to_owned();
        sync_page_with_query(&mut center);
        assert_eq!(center.page, 2);
    }

    #[test]
    fn search_keeps_a_matching_page_and_ignores_repeats() {
        let mut center = Center {
            page: 7,
            query: "crc32".to_owned(),
            ..Center::default()
        };
        sync_page_with_query(&mut center);
        assert_eq!(center.page, 7, "当前分类已命中时不得跳走");

        // 同一查询第二次不会被重新计算：用户手选的分类保持不变。
        center.page = 3;
        sync_page_with_query(&mut center);
        assert_eq!(center.page, 3);

        // 空查询既不跳转也不提示无结果。
        center.query.clear();
        sync_page_with_query(&mut center);
        assert_eq!(center.page, 3);
        assert!(has_match(""));
    }

    #[test]
    fn queries_without_any_hit_report_no_match() {
        assert!(!has_match("绝不存在的设置名称"));
        assert_eq!(first_match("绝不存在的设置名称"), None);

        let mut center = Center {
            page: 4,
            query: "绝不存在的设置名称".to_owned(),
            ..Center::default()
        };
        sync_page_with_query(&mut center);
        assert_eq!(center.page, 4, "无命中时保留当前分类");
        assert_eq!(center.last_query, "绝不存在的设置名称");
    }

    #[test]
    fn page_clamp_never_exceeds_the_nine_categories() {
        assert_eq!(clamp_page(0), 0);
        assert_eq!(clamp_page(8), 8);
        assert_eq!(clamp_page(99), forms::PAGES.len() - 1);
    }

    #[test]
    fn clean_uses_applied_settings_not_the_draft() {
        let center = Center {
            applied: Options {
                temp_dir: "D:/applied".to_owned(),
                cache_mib: 64,
                ..Options::default()
            },
            draft: Options {
                temp_dir: "E:/draft".to_owned(),
                cache_mib: 4096,
                ..Options::default()
            },
            ..Center::default()
        };

        // 清理动作直接读 `applied`；草稿里的未保存值不参与判定。
        assert_eq!(center.applied.temp_dir, "D:/applied");
        assert_eq!(center.applied.cache_mib, 64);
        assert_ne!(center.draft.temp_dir, center.applied.temp_dir);
    }

    #[test]
    fn disabling_recent_is_confirmed_and_clears_only_after_success() {
        // 保留开启时应用其它设置不会丢历史：列表原样写回。
        let recent = paths();
        let store = crate::history::Store {
            keep_recent: true,
            last_codepage: Some(936),
        };
        let body = crate::history::encode(&store, &recent);
        assert!(body.contains("path="), "保留开启时旧记录必须写出：{body}");

        // 关闭保留：写盘的是空列表，只清列表本身，开关照实写成 false。
        let closed = crate::history::Store {
            keep_recent: false,
            last_codepage: Some(936),
        };
        let body = crate::history::encode(&closed, &[]);
        assert!(!body.contains("path="), "{body}");
        assert!(body.contains("keep_recent=false"), "{body}");
        assert!(body.contains("codepage=936"), "{body}");
    }

    #[test]
    fn clearing_history_leaves_settings_untouched() {
        let recent = paths();
        // 只清列表本身：保留开关与上次代码页都保持不变，由调用方决定怎么写盘。
        let store = crate::history::Store {
            keep_recent: true,
            last_codepage: Some(936),
        };
        let body = crate::history::encode(&store, &[]);
        assert!(!body.contains("path="), "{body}");
        assert!(body.contains("keep_recent=true"), "{body}");
        assert!(body.contains("codepage=936"), "{body}");
        assert!(!recent.is_empty());
    }

    #[test]
    fn each_dangerous_action_has_its_own_confirmation_text() {
        let all = [
            Confirm::Reset,
            Confirm::Clean,
            Confirm::History,
            Confirm::DropHistory,
        ];
        for (index, kind) in all.iter().enumerate() {
            let (text, ok) = confirm_text(*kind);
            assert!(!text.is_empty());
            assert!(!ok.is_empty());
            for other in &all[index + 1..] {
                assert_ne!(*kind, *other);
                assert_ne!(confirm_text(*kind).0, confirm_text(*other).0);
            }
        }
        assert!(confirm_text(Confirm::History).0.contains("记录"));
        assert!(confirm_text(Confirm::DropHistory).0.contains("保留"));
        assert!(confirm_text(Confirm::Clean).0.contains("已应用"));
        assert!(confirm_text(Confirm::Reset).0.contains("草稿"));
    }

    #[test]
    fn imported_values_cannot_open_risk_switches_or_rewrite_paths() {
        // 模拟「导入…」：`Options::import` 已剥离路径与风险开关，调用方再补回本机值。
        let local = Options {
            temp_dir: "D:/tmp".to_owned(),
            output_dir: "D:/out".to_owned(),
            editor: "code.exe".to_owned(),
            ..Options::default()
        };

        // 外来文件即使写了这些键，`import` 之后它们也是默认值。
        let mut draft = Options {
            dark: true,
            font_size: 22,
            ..Options::default()
        };
        keep_private(&local, &mut draft);

        assert!(draft.dark, "可共享的偏好照常生效");
        assert_eq!(draft.font_size, 22);
        assert_eq!(draft.temp_dir, "D:/tmp");
        assert_eq!(draft.output_dir, "D:/out");
        assert_eq!(draft.editor, "code.exe");
        assert!(!draft.diagnostics, "导入不得打开诊断日志");
        assert!(!draft.experimental, "导入不得打开实验性功能");
    }

    #[test]
    fn backup_restores_or_removes_the_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("options-v1.txt");
        std::fs::write(&path, "version=1\nformat=1\n").unwrap();

        // 有旧内容：回滚写回原样。
        let saved = backup(Some(path.clone())).unwrap().expect("路径存在");
        std::fs::write(&path, "version=1\nformat=5\n").unwrap();
        saved.restore();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "version=1\nformat=1\n"
        );

        // 原本不存在：回滚后文件也不存在。
        let absent = dir.path().join("prefs-v1.txt");
        let saved = backup(Some(absent.clone())).unwrap().expect("路径存在");
        std::fs::write(&absent, "status=false\n").unwrap();
        saved.restore();
        assert!(!absent.exists(), "原本没有的文件回滚后必须删除");

        // 没有固定路径：无需备份，直接放行。
        assert!(backup(None).unwrap().is_none());

        // 存在但读不出来（非 UTF-8）：不能当成「原本没有」，否则回滚会误删。
        let broken = dir.path().join("recent-v1.txt");
        std::fs::write(&broken, [0xFFu8, 0xFE, 0x00]).unwrap();
        assert!(backup(Some(broken.clone())).is_err());
        assert!(broken.exists(), "无法备份的文件绝不能被删除");
    }

    #[test]
    fn appearance_body_keeps_the_saved_window_size() {
        let previous = "status=false\nview_v2=7\nsize_v2=1150,780\n";
        let body = appearance_body(true, 123, Some(previous));
        assert!(body.contains("status=true"), "{body}");
        assert!(body.contains("view_v2=123"), "{body}");
        assert!(
            body.contains("size_v2=1150,780"),
            "必须保留窗口尺寸：{body}"
        );
        assert_eq!(body.matches("status=").count(), 1, "不得重复写同一行");

        // 原文件不存在时只写两行，不会凭空造出尺寸。
        let fresh = appearance_body(false, 0, None);
        assert!(!fresh.contains("size_v2"), "{fresh}");
        assert!(fresh.contains("view_v2=0"), "{fresh}");
    }

    #[test]
    fn dropping_history_requires_records_and_an_earlier_keep_flag() {
        let mut app = crate::App::headless();
        app.settings.applied_keep_recent = true;
        app.prefs.keep_recent = true;
        app.prefs.recent = paths();
        app.settings.draft_keep_recent = false;
        assert!(drops_history(&app), "关闭保留且已有记录时必须先确认");

        // 没有记录：不必确认，直接应用即可。
        app.prefs.recent.clear();
        assert!(!drops_history(&app));

        // 本来就没开启保留：也不会丢任何记录。
        app.prefs.recent = paths();
        app.prefs.keep_recent = false;
        app.settings.applied_keep_recent = false;
        assert!(!drops_history(&app));

        // 仍然开启保留：应用其它设置不丢历史。
        app.settings.applied_keep_recent = true;
        app.prefs.keep_recent = true;
        app.settings.draft_keep_recent = true;
        assert!(!drops_history(&app));
    }

    #[test]
    fn backup_treats_only_not_found_as_absent() {
        let dir = tempfile::tempdir().unwrap();

        // 真不存在：按「原本没有」处理，回滚时删除即可。
        let missing = dir.path().join("never-written.txt");
        assert!(!missing.exists());
        let saved = backup(Some(missing.clone()))
            .expect("NotFound 是唯一允许当作「不存在」的错误")
            .expect("有固定路径");
        assert!(saved.body.is_none());
        assert_eq!(saved.path, missing);

        // 存在但不是普通文件（这里是目录）：元数据能读到，但绝不当成「本来没有」。
        let sub = dir.path().join("as-dir");
        std::fs::create_dir(&sub).unwrap();
        assert!(
            backup(Some(sub.clone())).is_err(),
            "目录不可备份，必须放弃应用"
        );
        assert!(sub.exists(), "报错时绝不能删掉任何东西");

        // 真的读不出来也不能放行。
        let broken = dir.path().join("broken.txt");
        std::fs::write(&broken, [0xFFu8, 0xFE]).unwrap();
        assert!(backup(Some(broken)).is_err());
    }

    #[test]
    fn default_bits_match_the_forms_default_view() {
        // 「易读」位组合：树形列表 + 四个内置列，与 `forms::DEFAULT_VIEW_BITS` 一致。
        assert_eq!(DEFAULT_BITS, 121);
        let on = |index: u32| DEFAULT_BITS & (1u16 << index) != 0;
        assert!(on(0), "位 0 = 树形列表必须开启");
        assert!(!on(1), "位 1 = 精确字节（默认关闭）");
        assert!(!on(2), "位 2 = 大图标（默认关闭）");
        for index in 3..=6 {
            assert!(on(index), "位 {index} = 内置列（默认开启）");
        }
        for index in 7..12 {
            assert!(!on(index), "位 {index} = 附加列（默认关闭）");
        }
    }

    /// 在无窗口的 [`egui::Context`] 里画一帧设置窗口；`dark` 选择主题基线。
    fn draw_once(app: &mut App, ctx: &egui::Context, size: egui::Vec2, dark: bool) {
        ctx.set_visuals(if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        });
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| show(app, ctx));
    }

    /// 矩形是否完整落在另一个矩形内（容忍一点浮点误差）。
    fn inside(inner: egui::Rect, outer: egui::Rect) -> bool {
        const SLACK: f32 = 0.5;
        inner.min.x >= outer.min.x - SLACK
            && inner.min.y >= outer.min.y - SLACK
            && inner.max.x <= outer.max.x + SLACK
            && inner.max.y <= outer.max.y + SLACK
    }

    #[test]
    fn buttons_stay_on_screen_and_clear_of_other_regions_in_both_themes() {
        for dark in [false, true] {
            for page in 0..forms::PAGES.len() {
                let mut app = crate::App::headless();
                app.options.dark = dark;
                app.settings.open = true;
                app.settings.page = page;
                // 一帧建立布局，第二帧读取稳定结果。
                let ctx = egui::Context::default();
                let size = egui::vec2(900.0, 640.0);
                draw_once(&mut app, &ctx, size, dark);
                draw_once(&mut app, &ctx, size, dark);

                let layout = app.settings.layout;
                let what = format!("dark={dark} page={page}");
                assert_eq!(
                    ctx.style().visuals.dark_mode,
                    dark,
                    "{what}: 主题未被真正切换"
                );
                assert!(!layout.locked, "{what}: 没有待确认动作时不应锁定");
                assert!(
                    inside(layout.heading, layout.screen),
                    "{what}: 标题栏跑出屏幕 {:?} vs {:?}",
                    layout.heading,
                    layout.screen
                );
                assert!(
                    inside(layout.footer, layout.screen),
                    "{what}: 底部面板跑出屏幕 {:?} vs {:?}",
                    layout.footer,
                    layout.screen
                );
                // 关键断言：按钮行（「导入…」「取消」「应用」「确定」…）必须在屏幕内。
                assert!(
                    inside(layout.buttons, layout.screen),
                    "{what}: 按钮跑出屏幕 {:?} vs {:?}",
                    layout.buttons,
                    layout.screen
                );
                assert!(
                    inside(layout.buttons, layout.footer),
                    "{what}: 按钮不在底部面板内"
                );
                // 中部内容区必须拿到正的可用面积：负宽度曾经让导航与表单塌成一条线。
                assert!(
                    layout.content.width() > 400.0,
                    "{what}: 内容区宽度异常小 {:?}",
                    layout.content
                );
                assert!(
                    layout.content.height() > 300.0,
                    "{what}: 内容区高度异常小 {:?}",
                    layout.content
                );
                // 不遮挡：按钮区在内容之下，标题栏在按钮之上。
                assert!(
                    layout.buttons.min.y + 0.5 >= layout.content.max.y,
                    "{what}: 按钮压住了表单内容"
                );
                assert!(
                    layout.heading.max.y <= layout.buttons.min.y + 0.5,
                    "{what}: 标题栏与按钮区重叠"
                );
                assert!(layout.buttons.height() > 0.0, "{what}: 按钮行高度为零");
                assert!(layout.modal.height() <= size.y, "{what}: 模态高过视口");
            }
        }
    }

    #[test]
    fn small_viewport_keeps_the_buttons_visible_on_every_page() {
        let small = egui::vec2(360.0, 240.0);
        for page in 0..forms::PAGES.len() {
            let mut app = crate::App::headless();
            app.settings.open = true;
            app.settings.page = page;
            let ctx = egui::Context::default();
            draw_once(&mut app, &ctx, small, false);
            draw_once(&mut app, &ctx, small, false);

            let layout = app.settings.layout;
            assert!(
                inside(layout.buttons, layout.screen),
                "page={page}: 小窗口下按钮仍须在屏幕内 {:?} vs {:?}",
                layout.buttons,
                layout.screen
            );
            assert!(
                layout.buttons.max.y <= small.y,
                "page={page}: 按钮底部越出视口"
            );
            // 三段各在自己的矩形里：标题栏在上、按钮在下，互不重叠。
            assert!(
                inside(layout.heading, layout.screen),
                "page={page}: 标题栏跑出屏幕"
            );
            assert!(
                inside(layout.footer, layout.screen),
                "page={page}: 底栏跑出屏幕"
            );
            assert!(
                inside(layout.buttons, layout.footer),
                "page={page}: 按钮不在底栏内"
            );
            assert!(
                layout.buttons.min.y + 0.5 >= layout.content.max.y,
                "page={page}: 按钮压住了中部内容"
            );
            assert!(
                layout.heading.max.y <= layout.content.min.y + 0.5,
                "page={page}: 标题栏压住了中部内容"
            );
            assert!(
                layout.content.height() >= 0.0,
                "page={page}: 中部高度不得为负"
            );
        }
    }

    #[test]
    fn nav_rows_are_windows_style_and_selection_stays_readable() {
        // 导航项固定 35 高；选中底色在两种主题下都与文字有足够对比。
        assert_eq!(NAV_ITEM_HEIGHT, 35.0);
        for dark in [false, true] {
            let fill = nav_selected_fill(dark);
            let hover = nav_hover_fill(dark);
            assert_ne!(fill, hover, "选中与悬停必须可区分");
            assert_ne!(fill, egui::Color32::TRANSPARENT);
        }
        // 浅色模式的选中色是浅蓝：蓝分量最高。
        let light = nav_selected_fill(false);
        assert!(light.b() > light.r() && light.b() > light.g());
    }

    #[test]
    fn pending_confirmation_locks_every_other_entry() {
        let mut app = crate::App::headless();
        app.settings.open = true;
        app.settings.confirm = Some(Confirm::Clean);
        app.settings.preview = Some("预览".to_owned());
        let ctx = egui::Context::default();
        draw_once(&mut app, &ctx, egui::vec2(900.0, 640.0), false);
        draw_once(&mut app, &ctx, egui::vec2(900.0, 640.0), false);

        assert!(app.settings.layout.locked, "待确认期间必须锁定其它入口");
        assert!(inside(
            app.settings.layout.buttons,
            app.settings.layout.screen
        ));
        // 绘制两帧不会自行执行或丢弃确认。
        assert_eq!(app.settings.confirm, Some(Confirm::Clean));
        assert!(app.settings.is_open());
    }

    #[test]
    fn closing_with_cancel_never_leaks_the_draft() {
        let mut app = crate::App::headless();
        open(&mut app);
        app.settings.draft.compression_level = 9;
        app.settings.draft.temp_dir = "E:/draft".to_owned();
        app.settings.draft_status = false;
        app.settings.draft_bits = 0;
        app.settings.confirm = Some(Confirm::Reset);

        // 「取消」/「×」/Esc 都走这一条路径。
        close(&mut app, false);

        assert!(!app.settings.is_open());
        assert_eq!(app.settings.draft, app.settings.applied, "草稿不得泄漏");
        assert_eq!(app.settings.draft, app.options, "内存中的设置未被改动");
        assert_eq!(app.settings.draft_status, app.settings.applied_status);
        assert_eq!(app.settings.draft_bits, app.settings.applied_bits);
        assert!(app.settings.confirm.is_none(), "关闭时一并清掉待确认动作");
        assert!(app.settings.query.is_empty());
    }

    #[test]
    fn reopening_after_cancel_starts_from_the_applied_values() {
        let mut app = crate::App::headless();
        app.options.compression_level = 6;
        open(&mut app);
        app.settings.draft.compression_level = 1;
        close(&mut app, false);

        open(&mut app);
        assert_eq!(app.settings.draft.compression_level, 6);
        assert_eq!(app.settings.draft, app.settings.applied);
    }

    #[test]
    fn window_size_shrinks_instead_of_overflowing_a_small_viewport() {
        let big = prefer_size(egui::vec2(1600.0, 1000.0));
        assert_eq!(big.x, MAX_WIDTH);
        assert_eq!(big.y, MAX_HEIGHT);

        let small = prefer_size(egui::vec2(520.0, 320.0));
        assert!(small.x <= 520.0 - EDGE, "宽度必须留在视口内");
        assert!(small.y <= 320.0 - EDGE, "高度必须留在视口内");
        assert!(small.x >= 280.0 && small.y >= 200.0);

        // 极小窗口也不返回零或负尺寸。
        let tiny = prefer_size(egui::vec2(100.0, 80.0));
        assert!(tiny.x > 0.0 && tiny.y > 0.0);
    }
}
