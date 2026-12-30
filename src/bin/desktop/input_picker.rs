//! 共享的压缩输入清单组件。
//!
//! 本模块只维护路径列表及其界面：不自行打开窗口，不读取拖放状态，也不压缩或删除文件。
//! 主程序通过 [`append`] 转发系统选择与拖放结果，通过 [`edit`] 绘制列表和处理逐行移除。
//!
//! 列表是紧凑的通栏行：左侧为统一的蓝色通用条目图标，中间两行分别是文件名与父目录，
//! 移除按钮固定在最右侧。行高固定为 [`ROW_HEIGHT`]，滚动始终走 `show_rows` 虚拟化，
//! 因此每帧只绘制可见行，不触碰文件系统。

use std::path::{Path, PathBuf};

use eframe::egui;

/// 列表每行高度，也是虚拟滚动传给 `show_rows` 的行高。
const ROW_HEIGHT: f32 = 44.0;

/// 折叠状态下列表展示的行数（不足时显示全部）。
const COLLAPSED_ROWS: usize = 3;

/// 展开后至少保留的行数，窗口很矮时列表也不会塌缩成一条。
const MIN_EXPANDED_ROWS: usize = 3;

/// 展开后列表最多展示的行数，超出部分在列表内部滚动。
const MAX_EXPANDED_ROWS: usize = 9;

/// 清单之外的区域（标题、定位、保存/操作按钮）至少要预留的高度。
///
/// 模态窗口内部的可用高度可能为无限或不准确，因此以窗口内容高度减去这块
/// 预留来估算列表能占的高度，保证小窗口里其余区域仍有可用的空间。
const NON_LIST_RESERVE: f32 = 340.0;

/// 图标列宽：左内边距、图标本身以及与文字的间距之和。
const ICON_COLUMN: f32 = 30.0;

/// 每行最右侧移除按钮所占的列宽。
const REMOVE_COLUMN: f32 = 30.0;

/// 非空列表当前应占用的行数。
///
/// 总数不超过 [`COLLAPSED_ROWS`] 时总是全部展示；折叠时最多三行；展开时按传入的
/// 可用高度换算，但至少 [`MIN_EXPANDED_ROWS`] 行、最多 [`MAX_EXPANDED_ROWS`] 行，
/// 多余条目在列表内部滚动。可用高度未知（非有限值，例如位于外层滚动区内或模态
/// 窗口算出无限高度）时按展开上限展示，绝不因无限高度而展开全部项数。
fn list_rows(total: usize, expanded: bool, available_height: f32) -> usize {
    if total <= COLLAPSED_ROWS {
        return total;
    }
    if !expanded {
        return COLLAPSED_ROWS;
    }
    let fits = if available_height.is_finite() {
        (available_height.max(0.0) / ROW_HEIGHT).floor() as usize
    } else {
        MAX_EXPANDED_ROWS
    };
    let cap = total.min(MAX_EXPANDED_ROWS);
    fits.clamp(MIN_EXPANDED_ROWS, cap)
}

/// 非空列表当前应占用的高度，与 [`list_rows`] 保持一致。
fn list_height(total: usize, expanded: bool, available_height: f32) -> f32 {
    list_rows(total, expanded, available_height) as f32 * ROW_HEIGHT
}

/// 是否需要在标题栏显示「展开/收起」按钮。
fn expand_toggle_visible(total: usize) -> bool {
    total > COLLAPSED_ROWS
}

/// 展开状态的记忆键。展开与否只是界面状态，不进入路径列表 API。
fn expanded_id() -> egui::Id {
    egui::Id::new("newzip_input_file_list_expanded")
}

fn list_expanded(ui: &egui::Ui) -> bool {
    ui.ctx()
        .data(|data| data.get_temp::<bool>(expanded_id()))
        .unwrap_or(false)
}

fn set_list_expanded(ui: &egui::Ui, expanded: bool) {
    ui.ctx()
        .data_mut(|data| data.insert_temp(expanded_id(), expanded));
}

/// 两个颜色按 `t` 线性混合，用来在正文色与列表底色之间取次级文字色。
fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let blend = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    egui::Color32::from_rgb(
        blend(a.r(), b.r()),
        blend(a.g(), b.g()),
        blend(a.b(), b.b()),
    )
}

/// 一帧内复用的行配色，避免每行重复折算视觉样式。
#[derive(Clone, Copy)]
struct RowPalette {
    /// 文件名：正文色，保证高对比。
    text: egui::Color32,
    /// 父目录：正文色向列表底色退一档，清楚但不抢文件名。
    dir: egui::Color32,
    /// 移除按钮的常态颜色。
    weak: egui::Color32,
    /// 整行悬停底色。
    hover_fill: egui::Color32,
    /// 移除按钮悬停底色。
    button_hover: egui::Color32,
    /// 行间细分隔线。
    separator: egui::Color32,
    /// 浅蓝图标色。
    icon: egui::Color32,
}

impl RowPalette {
    fn from_ui(ui: &egui::Ui, list_fill: egui::Color32) -> Self {
        let dark = ui.visuals().dark_mode;
        let text = ui.visuals().text_color();
        Self {
            text,
            dir: mix(text, list_fill, 0.30),
            weak: ui.visuals().weak_text_color(),
            hover_fill: if dark {
                egui::Color32::from_gray(48)
            } else {
                egui::Color32::from_gray(236)
            },
            button_hover: if dark {
                egui::Color32::from_gray(70)
            } else {
                egui::Color32::from_gray(216)
            },
            separator: if dark {
                egui::Color32::from_white_alpha(14)
            } else {
                egui::Color32::from_black_alpha(14)
            },
            icon: if dark {
                egui::Color32::from_rgb(128, 188, 255)
            } else {
                egui::Color32::from_rgb(74, 144, 217)
            },
        }
    }
}

/// 绘制行所需的只读参数。
struct RowContext<'a> {
    palette: &'a RowPalette,
    row_width: f32,
    total: usize,
}

/// 通用条目图标：带折角的页形轮廓与两条文字线。
///
/// 清单里不再按路径文字猜测类型，所有条目统一使用这枚蓝色图标。
fn paint_entry_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.2_f32, color);
    let fold = 3.5;
    let icon = egui::Rect::from_center_size(rect.center(), egui::vec2(11.0, 13.0));
    painter.rect_stroke(icon, 1.5, stroke, egui::StrokeKind::Inside);
    // 折角：一条斜边和两条短边，视觉上像纸张翻角。
    painter.line_segment(
        [
            egui::pos2(icon.right() - fold, icon.top()),
            egui::pos2(icon.right(), icon.top() + fold),
        ],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(icon.right() - fold, icon.top()),
            egui::pos2(icon.right() - fold, icon.top() + fold),
        ],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(icon.right() - fold, icon.top() + fold),
            egui::pos2(icon.right(), icon.top() + fold),
        ],
        stroke,
    );
    let line_stroke = egui::Stroke::new(1.0_f32, color.gamma_multiply(0.8));
    for line in 0..2 {
        let y = icon.bottom() - 4.5 - line as f32 * 3.0;
        painter.line_segment(
            [
                egui::pos2(icon.left() + 2.5, y),
                egui::pos2(icon.right() - 2.5, y),
            ],
            line_stroke,
        );
    }
}

/// 绘制一行；返回本帧是否点击了移除按钮。
fn show_row(ui: &mut egui::Ui, index: usize, path: &Path, row: &RowContext<'_>) -> bool {
    let size = egui::vec2(row.row_width, ROW_HEIGHT);
    let rect = egui::Rect::from_min_size(ui.cursor().min, size);

    // 悬停底色与分隔线必须在文字之前绘制，才能留在内容下方。
    if ui.rect_contains_pointer(rect) {
        ui.painter().rect_filled(
            rect.shrink2(egui::vec2(1.0, 1.5)),
            6.0,
            row.palette.hover_fill,
        );
    }
    if index + 1 < row.total {
        ui.painter().line_segment(
            [
                egui::pos2(rect.left() + ICON_COLUMN, rect.bottom()),
                egui::pos2(rect.right(), rect.bottom()),
            ],
            egui::Stroke::new(1.0_f32, row.palette.separator),
        );
    }

    let full_path = path.to_string_lossy().into_owned();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| full_path.clone());
    let directory = path
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .filter(|parent| !parent.is_empty());

    let mut remove = false;
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            // 行内三个列自己排布，不额外留间距，保证通栏对齐。
            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;

            let (icon_column, _) =
                ui.allocate_exact_size(egui::vec2(ICON_COLUMN, ROW_HEIGHT), egui::Sense::hover());
            let icon_box = egui::Rect::from_center_size(
                egui::pos2(icon_column.left() + 13.0, icon_column.center().y),
                egui::vec2(15.0, 15.0),
            );
            paint_entry_icon(ui.painter(), icon_box, row.palette.icon);

            let text_width = (ui.available_width() - REMOVE_COLUMN).max(0.0);
            const NAME_HEIGHT: f32 = 19.0;
            const DIR_HEIGHT: f32 = 14.0;
            const LINE_GAP: f32 = 1.0;
            let text_height = if directory.is_some() {
                NAME_HEIGHT + LINE_GAP + DIR_HEIGHT
            } else {
                NAME_HEIGHT
            };
            let top_pad = ((ROW_HEIGHT - text_height) * 0.5).max(0.0);

            let text_response = ui
                .allocate_ui_with_layout(
                    egui::vec2(text_width, ROW_HEIGHT),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(text_width);
                        ui.set_min_height(ROW_HEIGHT);
                        ui.spacing_mut().item_spacing.y = LINE_GAP;
                        ui.add_space(top_pad);
                        let name_response = ui
                            .allocate_ui_with_layout(
                                egui::vec2(text_width, NAME_HEIGHT),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_max_width(text_width);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&name)
                                                .strong()
                                                .color(row.palette.text),
                                        )
                                        .truncate(),
                                    )
                                },
                            )
                            .inner;
                        match &directory {
                            Some(directory) => {
                                let dir_response = ui
                                    .allocate_ui_with_layout(
                                        egui::vec2(text_width, DIR_HEIGHT),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.set_max_width(text_width);
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(directory)
                                                        .small()
                                                        .color(row.palette.dir),
                                                )
                                                .truncate(),
                                            )
                                        },
                                    )
                                    .inner;
                                name_response.union(dir_response)
                            }
                            None => name_response,
                        }
                    },
                )
                .inner;
            // 完整路径只提示一次（两行都可能被截断）。
            text_response.on_hover_ui(|ui| {
                ui.set_max_width(520.0);
                ui.label(&full_path);
            });

            let (remove_column, _) =
                ui.allocate_exact_size(egui::vec2(REMOVE_COLUMN, ROW_HEIGHT), egui::Sense::hover());
            let button_rect = egui::Rect::from_center_size(
                egui::pos2(remove_column.right() - 13.0, remove_column.center().y),
                egui::vec2(24.0, 24.0),
            );
            let response = ui.interact(
                button_rect,
                ui.id().with(("newzip_input_remove", index)),
                egui::Sense::click(),
            );
            let active = response.hovered() || response.is_pointer_button_down_on();
            if active {
                ui.painter()
                    .rect_filled(button_rect, 5.0, row.palette.button_hover);
            }
            ui.painter().text(
                button_rect.center(),
                egui::Align2::CENTER_CENTER,
                "×",
                egui::FontId::proportional(17.0),
                if active {
                    row.palette.text
                } else {
                    row.palette.weak
                },
            );
            if response.clicked() {
                remove = true;
            }
            response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("移除该文件");
        },
    );
    remove
}

/// 绘制可重复添加的输入文件清单，返回本帧列表是否发生变化。
///
/// 系统选择器为非模态：点击「继续添加」只发起请求，结果在之后的帧由
/// `native_pick::take` 取回并合入清单；拖放路径由主程序通过 [`append`] 转发。
pub(super) fn edit(
    ui: &mut egui::Ui,
    inputs: &mut Vec<PathBuf>,
    single: bool,
    error: &mut Option<String>,
) -> bool {
    let mut changed = false;
    let accent = ui.visuals().selection.bg_fill;

    // 系统选择器为非模态：结果在之后的帧由后台投递，这里取走并合入清单。
    // 仅在压缩模式取走结果，避免消费掉打开压缩包等其他选择器投递的路径。
    if crate::native_pick::pending_mode(ui.ctx()) == Some(crate::native_pick::PickMode::Compress) {
        match crate::native_pick::take(ui.ctx()) {
            Some(Ok(paths)) => changed |= append(inputs, paths, single, error),
            Some(Err(err)) => *error = Some(err),
            None => {}
        }
    }

    let mut expanded = list_expanded(ui);
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("文件").size(15.0).strong());
        ui.label(
            egui::RichText::new(format!("{} 项", inputs.len()))
                .small()
                .color(ui.visuals().weak_text_color()),
        );
        if expand_toggle_visible(inputs.len()) {
            let label = if expanded { "收起" } else { "展开" };
            // 链接式无边框按钮：正文号字体配主题链接色，明暗主题都能读清。
            // 不使用 ▴/▾，避免字体缺字；热区固定 48×28，保证好点。
            let link = ui.visuals().hyperlink_color;
            let font = egui::TextStyle::Body.resolve(ui.style());
            let size = egui::vec2(48.0, 28.0);
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            let response = ui
                .interact(
                    rect,
                    ui.id().with("newzip_input_expand_toggle"),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(if expanded {
                    "收起到三行"
                } else {
                    "展开列表，更多文件可滚动查看"
                });
            // 悬停时补一层淡色底，让无边框的链接按钮也能看出可点区域；
            // 底色先画、文字后画，不会遮住标签。
            if response.hovered() || response.is_pointer_button_down_on() {
                ui.painter().rect_filled(
                    rect,
                    5.0,
                    egui::Color32::from_rgba_unmultiplied(
                        link.r(),
                        link.g(),
                        link.b(),
                        if ui.visuals().dark_mode { 40 } else { 28 },
                    ),
                );
            }
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                label,
                font,
                link,
            );
            if response.clicked() {
                expanded = !expanded;
                set_list_expanded(ui, expanded);
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let picking = crate::native_pick::pending(ui.ctx());
            let label = match (single, picking) {
                (true, false) => "＋ 选择文件",
                (true, true) => "选择中…",
                (false, false) => "＋ 继续添加",
                (false, true) => "添加中…",
            };
            let response = ui.add_enabled(
                !picking,
                egui::Button::new(
                    egui::RichText::new(label)
                        .strong()
                        .color(contrast_text(accent)),
                )
                .fill(accent)
                .corner_radius(6.0)
                .min_size(egui::vec2(0.0, 30.0)),
            );
            if response.clicked() {
                let started = crate::native_pick::start(ui.ctx());
                if let Err(err) = started {
                    *error = Some(err);
                }
            }
            response.on_hover_text(if picking {
                "系统选择器正在运行，完成后会自动加入清单"
            } else if single {
                "选择一个文件"
            } else {
                "继续添加文件"
            });
        });
    });
    ui.add_space(6.0);

    // 由主程序转发拖入事件；这里只负责显示悬停反馈。
    let drop_hovered = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    let frame_stroke = if drop_hovered {
        egui::Stroke::new(1.5_f32, accent)
    } else {
        ui.visuals().widgets.noninteractive.bg_stroke
    };
    let list_fill = if ui.visuals().dark_mode {
        egui::Color32::from_gray(30)
    } else {
        egui::Color32::from_gray(248)
    };
    // 展开时不能直接依赖 ui.available_height()：模态窗口内它可能为无限或不准确。
    // 改用窗口内容高度减去标题、定位、保存/操作等非列表区域至少需要的空间，
    // 余下的部分才给列表；展开最多九行，超出的条目在列表内部滚动。
    let available_height = ui.ctx().content_rect().height() - NON_LIST_RESERVE;
    let list_height_px = list_height(inputs.len(), expanded, available_height);
    let visible_rows = list_rows(inputs.len(), expanded, available_height);

    let list = egui::Frame::new()
        .fill(list_fill)
        .stroke(frame_stroke)
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(6, 4));
    list.show(ui, |ui| {
        ui.set_width(ui.available_width());
        if inputs.is_empty() {
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 64.0),
                egui::Layout::centered_and_justified(egui::Direction::TopDown),
                |ui| {
                    ui.label(
                        egui::RichText::new(if drop_hovered {
                            "松开以添加文件"
                        } else if single {
                            "拖入一个文件，或点击右上方选择"
                        } else {
                            "拖入文件到这里，或点击右上方继续添加"
                        })
                        .small()
                        .color(if drop_hovered {
                            accent
                        } else {
                            ui.visuals().weak_text_color()
                        }),
                    );
                },
            );
            return;
        }

        // 行间不能有额外间距：show_rows 按 ROW_HEIGHT 划分行块，间距若与步长
        // 不一致会让滚动位置逐行漂移。这里在创建滚动区之前就归零。
        ui.spacing_mut().item_spacing.y = 0.0;

        let palette = RowPalette::from_ui(ui, list_fill);
        // 出现滚动条时给右侧留一点空隙，避免移除按钮压到滚动条上。
        let scrolling = inputs.len() > visible_rows.max(1);
        let row_width = (ui.available_width() - if scrolling { 8.0 } else { 0.0 }).max(0.0);
        let row = RowContext {
            palette: &palette,
            row_width,
            total: inputs.len(),
        };
        let mut remove = None;
        egui::ScrollArea::vertical()
            .id_salt("newzip_input_file_list")
            .max_height(list_height_px)
            .auto_shrink([false, true])
            .show_rows(ui, ROW_HEIGHT, inputs.len(), |ui, rows| {
                for index in rows {
                    let Some(path) = inputs.get(index) else {
                        continue;
                    };
                    if show_row(ui, index, path, &row) {
                        remove = Some(index);
                    }
                }
            });
        if let Some(index) = remove {
            inputs.remove(index);
            changed = true;
        }
    });

    changed
}

/// 向清单追加系统选择器或拖放转发的路径，返回清单是否发生变化。
///
/// 多文件模式忽略重复项；Windows 下比较路径时忽略 ASCII 大小写。单文件模式仅接受
/// 恰好一个非目录路径，目录或多项会使整批失败且不修改原清单。空结果视为取消。
pub(super) fn append(
    inputs: &mut Vec<PathBuf>,
    incoming: Vec<PathBuf>,
    single: bool,
    error: &mut Option<String>,
) -> bool {
    if incoming.is_empty() {
        return false;
    }

    if single {
        if incoming.len() != 1 {
            *error = Some("单文件模式一次只能选择一个文件。".to_owned());
            return false;
        }
        let path = &incoming[0];
        if path.is_dir() {
            *error = Some("请选择文件，不能选择文件夹。".to_owned());
            return false;
        }
        if inputs.len() == 1 && same_path(&inputs[0], path) {
            *error = None;
            return false;
        }
        inputs.clear();
        inputs.extend(incoming);
        *error = None;
        return true;
    }

    let original_len = inputs.len();
    for path in incoming {
        if !inputs.iter().any(|existing| same_path(existing, &path)) {
            inputs.push(path);
        }
    }
    let changed = inputs.len() != original_len;
    if changed {
        *error = None;
    }
    changed
}

/// 判断两个路径是否应视为同一项。
fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// 为按钮填充色挑选对比度足够的文字色。
fn contrast_text(fill: egui::Color32) -> egui::Color32 {
    let color = fill.to_normalized_gamma_f32();
    let luminance = 0.2126 * color[0] + 0.7152 * color[1] + 0.0722 * color[2];
    if luminance > 0.55 {
        egui::Color32::BLACK
    } else {
        egui::Color32::WHITE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(items: &[&str]) -> Vec<PathBuf> {
        items.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn append_adds_files_and_deduplicates_each_batch() {
        let mut inputs = paths(&["a.txt", "b.txt"]);
        let mut error = Some("old error".to_owned());
        assert!(append(
            &mut inputs,
            paths(&["b.txt", "c.txt", "c.txt", "d.txt"]),
            false,
            &mut error,
        ));
        assert_eq!(inputs, paths(&["a.txt", "b.txt", "c.txt", "d.txt"]));
        assert_eq!(error, None);
    }

    #[test]
    fn duplicate_only_append_and_cancel_keep_original_list() {
        let mut inputs = paths(&["a.txt", "b.txt"]);
        let original = inputs.clone();
        let mut error = Some("existing".to_owned());
        assert!(!append(
            &mut inputs,
            paths(&["b.txt", "a.txt"]),
            false,
            &mut error,
        ));
        assert!(!append(&mut inputs, Vec::new(), false, &mut error));
        assert_eq!(inputs, original);
    }

    #[cfg(windows)]
    #[test]
    fn windows_deduplicates_ascii_case_insensitively() {
        let mut inputs = paths(&[r"C:\Data\Report.TXT"]);
        let mut error = None;
        assert!(append(
            &mut inputs,
            paths(&[r"c:\dATA\rEPORT.txt", r"C:\Data\Other.txt"]),
            false,
            &mut error,
        ));
        assert_eq!(
            inputs,
            paths(&[r"C:\Data\Report.TXT", r"C:\Data\Other.txt"])
        );
    }

    #[test]
    fn removal_uses_current_index_and_empty_list_can_be_refilled() {
        let mut inputs = paths(&["a.txt", "b.txt", "c.txt"]);
        inputs.remove(1);
        assert_eq!(inputs, paths(&["a.txt", "c.txt"]));
        inputs.clear();
        let mut error = None;
        assert!(append(&mut inputs, paths(&["new.txt"]), false, &mut error));
        assert_eq!(inputs, paths(&["new.txt"]));
    }

    #[test]
    fn single_replaces_one_file_and_repeat_is_not_a_change() {
        let mut inputs = paths(&["old.txt"]);
        let mut error = None;
        assert!(append(&mut inputs, paths(&["new.txt"]), true, &mut error));
        assert_eq!(inputs, paths(&["new.txt"]));
        assert!(!append(&mut inputs, paths(&["new.txt"]), true, &mut error));
        assert_eq!(inputs, paths(&["new.txt"]));
        assert!(!append(&mut inputs, Vec::new(), true, &mut error));
    }

    #[test]
    fn single_rejects_multiple_files_without_modifying_inputs() {
        let mut inputs = paths(&["original.txt"]);
        let original = inputs.clone();
        let mut error = None;
        assert!(!append(
            &mut inputs,
            paths(&["a.txt", "b.txt"]),
            true,
            &mut error,
        ));
        assert_eq!(inputs, original);
        assert!(error.is_some());
    }

    #[test]
    fn single_rejects_directory_without_modifying_inputs() {
        let directory = std::env::temp_dir();
        let mut inputs = paths(&["original.txt"]);
        let original = inputs.clone();
        let mut error = None;
        assert!(!append(&mut inputs, vec![directory], true, &mut error,));
        assert_eq!(inputs, original);
        assert!(error.is_some());
    }

    #[test]
    fn short_lists_always_show_every_row_and_hide_the_toggle() {
        for total in 0..=COLLAPSED_ROWS {
            assert_eq!(list_rows(total, false, 600.0), total);
            assert_eq!(list_rows(total, true, 600.0), total);
            assert_eq!(list_height(total, true, 600.0), total as f32 * ROW_HEIGHT);
            assert!(!expand_toggle_visible(total));
        }
        assert!(expand_toggle_visible(COLLAPSED_ROWS + 1));
    }

    #[test]
    fn collapsed_list_is_capped_at_three_rows() {
        for total in [COLLAPSED_ROWS + 1, 10, 1000] {
            assert_eq!(list_rows(total, false, 5000.0), COLLAPSED_ROWS);
            assert_eq!(
                list_height(total, false, 5000.0),
                COLLAPSED_ROWS as f32 * ROW_HEIGHT
            );
        }
    }

    #[test]
    fn expanded_list_fills_available_height_and_caps_at_nine_rows() {
        // 五行 + 半行余量：只放得下五行。
        let available = 5.0 * ROW_HEIGHT + ROW_HEIGHT * 0.5;
        assert_eq!(list_rows(50, true, available), 5);
        assert_eq!(list_height(50, true, available), 5.0 * ROW_HEIGHT);
        // 高度充裕时也不超过九行，超出的条目改在列表内部滚动。
        assert_eq!(list_rows(50, true, 100_000.0), MAX_EXPANDED_ROWS);
        assert_eq!(
            list_height(50, true, 100_000.0),
            MAX_EXPANDED_ROWS as f32 * ROW_HEIGHT
        );
        // 总项数少于上限时只画实际条目。
        assert_eq!(list_rows(4, true, 100_000.0), 4);
        assert_eq!(
            list_rows(MAX_EXPANDED_ROWS, true, 100_000.0),
            MAX_EXPANDED_ROWS
        );
    }

    #[test]
    fn expanded_list_has_a_floor_and_caps_unknown_height() {
        // 极矮：至少保留最小行数，绝不塌缩成零行。
        assert_eq!(list_rows(50, true, 0.0), MIN_EXPANDED_ROWS);
        assert_eq!(list_rows(50, true, ROW_HEIGHT), MIN_EXPANDED_ROWS);
        assert!(list_height(50, true, 0.0) >= MIN_EXPANDED_ROWS as f32 * ROW_HEIGHT);
        // 非有限高度（例如模态窗口的无限可用高度）不能展开全部项数，只到上限。
        assert_eq!(list_rows(50, true, f32::INFINITY), MAX_EXPANDED_ROWS);
        assert_eq!(list_rows(50, true, f32::NAN), MAX_EXPANDED_ROWS);
        // 总项数不超过上限时，未知高度也不会画出多余行。
        assert_eq!(list_rows(5, true, f32::INFINITY), 5);
    }

    #[test]
    fn row_count_shrinks_back_when_items_are_removed() {
        // 删到不超过三行时，即使展开状态被记住也只显示剩余行，切换按钮随之隐藏。
        assert_eq!(list_rows(5, true, 600.0), 5);
        assert_eq!(list_rows(3, true, 600.0), 3);
        assert!(!expand_toggle_visible(3));
    }
}
