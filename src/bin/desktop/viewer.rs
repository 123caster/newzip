//! 压缩包内图片查看器：跟随主题调色板的独立前景窗口。
//!
//! 图片按 GUI 传入的过滤顺序跨目录浏览，非图片条目会被跳过；原文件字节只
//! 在用户主动“另存”时写出，并且强制不覆盖已有文件。
//! 所有颜色经 [`Palette`]（theme.rs）取语义槽位，深浅模式由 `theme::apply`
//! 写入的全局 `Visuals` 决定；“适应窗口”开关同样来自 `theme::viewer_fit`。

use std::collections::HashSet;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use anyhow::{Context as _, Result, bail};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Key, Layout, Margin, Modifiers,
    Order, PointerButton, Rect, RichText, Sense, Shape, Stroke, StrokeKind, TextureOptions,
    UiBuilder, Vec2, pos2, vec2,
};
use newzip::Entry;
use zeroize::Zeroizing;

use crate::theme::{self, Palette};

/// 单个图片文件的最大解压字节数，防止压缩炸弹。
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// 单边像素上限。
const MAX_DIMENSION: u32 = 16_384;
/// 总像素上限（约 160 MiB RGBA 数据）。
const MAX_PIXELS: u64 = 40_000_000;

#[derive(Clone)]
struct Item {
    /// 压缩包内的原始条目下标，直接传给 `newzip::read_entry`。
    index: usize,
    name: String,
}

struct Decoded {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

struct Shown {
    texture: egui::TextureHandle,
    bytes: Vec<u8>,
    width: u32,
    height: u32,
}

struct Failure {
    message: String,
    needs_password: bool,
}

struct Reply {
    generation: u64,
    pos: usize,
    result: std::result::Result<(Vec<u8>, Decoded), Failure>,
}

/// 图片查看器状态。默认关闭，可直接由 GUI 的 `Default` 容器持有。
#[derive(Default)]
pub(crate) struct Viewer {
    open: bool,
    archive: PathBuf,
    items: Vec<Item>,
    current: usize,
    /// 本次查看期间复用的密码；关闭或切换压缩包时由 `Zeroizing` 立即清零。
    password: Option<Zeroizing<String>>,
    password_open: bool,
    password_input: String,
    password_focus: bool,
    image: Option<Shown>,
    error: Option<String>,
    notice: Option<String>,
    loading: bool,
    rx: Option<Receiver<Reply>>,
    pending: Option<usize>,
    attempted: Option<(u64, usize)>,
    generation: u64,
    zoom: f32,
    pan: Vec2,
    rotation_q: u8,
    fullscreen: bool,
}

impl Viewer {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// 打开指定条目。`order` 是 GUI 当前过滤/排序后的条目下标序列。
    ///
    /// 只保留图片文件并按 `order` 去重；`index` 必须本身是图片。后台读取
    /// 延迟到第一次 `show`，因此 `open` 本身不产生 I/O。
    pub fn open(
        &mut self,
        ctx: &egui::Context,
        archive: std::path::PathBuf,
        files: &[newzip::Entry],
        index: usize,
        order: Vec<usize>,
    ) {
        let (items, current) = build_items(files, &order, index);
        let Some(current) = current else {
            return;
        };
        if items.is_empty() {
            return;
        }

        let same_archive = self.archive.as_path() == archive.as_path();
        if !same_archive {
            // 不同压缩包绝不沿用上一个压缩包的密码。
            self.password = None;
        }

        self.archive = archive;
        self.items = items;
        self.current = current;
        self.open = true;
        self.password_open = false;
        self.password_input.clear();
        self.password_focus = false;
        self.image = None;
        self.error = None;
        self.notice = None;
        self.pending = None;
        self.attempted = None;
        self.generation = self.generation.wrapping_add(1).max(1);
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.rotation_q = 0;
        ctx.request_repaint();
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        if !self.zoom.is_finite() || self.zoom <= 0.0 {
            self.zoom = 1.0;
        }

        self.poll(ctx);

        // 密码框优先接管键盘；它关闭后再处理图片快捷键。
        let mut close = false;
        if self.password_open {
            let (escape, enter) = ctx.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::Escape),
                    i.consume_key(Modifiers::NONE, Key::Enter),
                )
            });
            if escape {
                self.password_open = false;
                self.password_input.clear();
            } else if enter {
                self.submit_password(ctx);
            }
        } else {
            let (escape, left, right, f11) = ctx.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::Escape),
                    i.consume_key(Modifiers::NONE, Key::ArrowLeft),
                    i.consume_key(Modifiers::NONE, Key::ArrowRight),
                    i.consume_key(Modifiers::NONE, Key::F11),
                )
            });
            if escape {
                close = true;
            }
            if left {
                self.navigate(-1);
            }
            if right {
                self.navigate(1);
            }
            if f11 {
                self.toggle_fullscreen(ctx);
            }
        }

        if close {
            self.close(ctx);
            return;
        }

        self.ensure_load(ctx);

        // 主题调色板：跟随 theme::apply 写入的全局 Visuals，深浅模式同步换色。
        let pal = Palette::current(ctx);
        let fit = theme::viewer_fit(ctx);

        let screen = ctx.content_rect();
        let panel = self.panel_rect(screen);

        // 半透明遮罩承担模态输入拦截；点击面板外可关闭。
        let mut outside_clicked = false;
        egui::Area::new(egui::Id::new("newzip_viewer_scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .movable(false)
            .show(ctx, |ui| {
                let (rect, response) =
                    ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(0), pal.scrim);
                if response.clicked() {
                    outside_clicked = response
                        .interact_pointer_pos()
                        .is_some_and(|p| !panel.contains(p));
                }
            });
        if outside_clicked {
            self.close(ctx);
            return;
        }

        let mut header_h = (panel.height() * 0.13).clamp(32.0, 58.0);
        let mut bar_h = (panel.height() * 0.12).clamp(34.0, 54.0);
        if header_h + bar_h > panel.height() {
            let third = (panel.height().max(0.0) / 3.0).max(1.0);
            header_h = third;
            bar_h = third;
        }
        let header = Rect::from_min_size(panel.min, vec2(panel.width(), header_h));
        let bar = Rect::from_min_size(
            pos2(panel.left(), panel.bottom() - bar_h),
            vec2(panel.width(), bar_h),
        );
        let canvas = Rect::from_min_max(
            pos2(panel.left(), header.bottom()),
            pos2(panel.right(), bar.top()),
        );

        let mut header_close = false;
        egui::Area::new(egui::Id::new("newzip_viewer_panel"))
            .order(Order::Foreground)
            .fixed_pos(panel.min)
            .movable(false)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(panel.size(), Sense::hover());
                let painter = ui.painter().clone();

                painter.rect_filled(rect, CornerRadius::same(16), pal.bg);
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(16),
                    Stroke::new(1.0_f32, pal.border),
                    StrokeKind::Inside,
                );
                // 顶部强调色细条，保持大图上的品牌感。
                painter.rect_filled(
                    Rect::from_min_size(rect.min, vec2(rect.width(), 3.0)),
                    CornerRadius {
                        nw: 16,
                        ne: 16,
                        sw: 0,
                        se: 0,
                    },
                    pal.accent,
                );

                self.paint_header(ui, &painter, panel, header, &mut header_close, &pal);
                self.paint_canvas(ui, &painter, canvas, ctx, &pal, fit);
                self.paint_bar(ui, &painter, bar, ctx, &mut header_close, &pal);
            });

        if header_close {
            self.close(ctx);
            return;
        }

        if self.password_open {
            self.paint_password(ctx, &pal);
        }

        // 工具栏上的翻页/密码提交可能刚刚改变了目标，同一帧内尽快发起读取。
        if self.open && !self.password_open {
            self.ensure_load(ctx);
        }
    }

    fn navigate(&mut self, delta: isize) {
        if self.items.len() < 2 {
            return;
        }
        let Some(pos) = step_pos(self.current, self.items.len(), delta) else {
            return;
        };
        self.current = pos;
        self.generation = self.generation.wrapping_add(1).max(1);
        self.image = None;
        self.error = None;
        self.notice = None;
        self.attempted = None;
        self.pending = None;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.rotation_q = 0;
    }

    fn close(&mut self, ctx: &egui::Context) {
        if self.fullscreen {
            self.fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        self.open = false;
        self.password_open = false;
        self.password_input.clear();
        self.password_focus = false;
        self.password = None;
        self.items.clear();
        self.image = None;
        self.error = None;
        self.notice = None;
        self.pending = None;
        self.attempted = None;
        self.generation = self.generation.wrapping_add(1).max(1);
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.rotation_q = 0;
        // 保留正在进行的线程与接收端：重新打开时先等它结束，避免并发解码，
        // 其过期结果由 generation 校验丢弃。
        ctx.request_repaint();
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
        ctx.request_repaint();
    }

    fn panel_rect(&self, screen: Rect) -> Rect {
        if self.fullscreen {
            screen
        } else {
            let pad = (screen.width().min(screen.height()) * 0.035).clamp(8.0, 22.0);
            let panel = screen.shrink(pad);
            if panel.width() >= 32.0 && panel.height() >= 32.0 {
                panel
            } else {
                screen
            }
        }
    }

    fn submit_password(&mut self, ctx: &egui::Context) {
        let entered = std::mem::take(&mut self.password_input);
        if entered.is_empty() {
            return;
        }
        // 密码只保存在内存中供后续条目解密，绝不写日志或错误字符串。
        self.password = Some(Zeroizing::new(entered));
        self.password_open = false;
        self.password_focus = false;
        self.image = None;
        self.error = None;
        self.notice = None;
        self.pending = None;
        self.attempted = None;
        self.generation = self.generation.wrapping_add(1).max(1);
        ctx.request_repaint();
    }

    fn ensure_load(&mut self, ctx: &egui::Context) {
        if !self.open || self.password_open || self.items.is_empty() {
            return;
        }
        if self.image.is_some() {
            return;
        }
        if self.loading {
            self.pending = Some(self.current);
            return;
        }

        let key = (self.generation, self.current);
        if self.attempted == Some(key) {
            // 失败后保留错误信息；不在每帧自动重试。
            return;
        }
        self.start_load(ctx, key);
    }

    fn start_load(&mut self, ctx: &egui::Context, key: (u64, usize)) {
        let Some(item) = self.items.get(key.1) else {
            return;
        };
        let archive = self.archive.clone();
        let index = item.index;
        let password = self.password.clone();
        let (tx, rx) = mpsc::channel();

        self.pending = None;
        self.attempted = Some(key);
        self.loading = true;
        self.error = None;
        self.rx = Some(rx);

        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let password = password.as_deref().map(String::as_str);
            let result = read_and_decode(&archive, index, password);
            let _ = tx.send(Reply {
                generation: key.0,
                pos: key.1,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(reply) => {
                self.loading = false;
                let current =
                    reply.generation == self.generation && reply.pos == self.current && self.open;
                if current {
                    match reply.result {
                        Ok((bytes, decoded)) => {
                            let color = egui::ColorImage::from_rgba_unmultiplied(
                                [decoded.width as usize, decoded.height as usize],
                                &decoded.pixels,
                            );
                            let texture = ctx.load_texture(
                                format!("newzip-viewer-{}-{}", reply.generation, reply.pos),
                                color,
                                TextureOptions::LINEAR,
                            );
                            self.image = Some(Shown {
                                texture,
                                bytes,
                                width: decoded.width,
                                height: decoded.height,
                            });
                            self.error = None;
                        }
                        Err(failure) => {
                            self.error = Some(failure.message);
                            if failure.needs_password {
                                // 错误密码不再保留，下一次输入必须重新提供。
                                self.password = None;
                                self.password_open = true;
                                self.password_input.clear();
                                self.password_focus = true;
                            }
                        }
                    }
                }
            }
            Err(TryRecvError::Empty) => {
                self.rx = Some(rx);
            }
            Err(TryRecvError::Disconnected) => {
                self.loading = false;
                if self.image.is_none() && self.error.is_none() {
                    self.error = Some("图片载入线程意外结束".to_owned());
                }
            }
        }
    }

    fn paint_header(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        panel: Rect,
        header: Rect,
        close: &mut bool,
        pal: &Palette,
    ) {
        let h = header.height();
        let icon_size = (h * 0.62).clamp(18.0, 32.0).min((h - 4.0).max(8.0));
        let icon = Rect::from_center_size(
            pos2(header.left() + 16.0 + icon_size * 0.5, header.center().y),
            Vec2::splat(icon_size),
        );
        painter.rect_filled(icon, CornerRadius::same(8), pal.accent);
        let inner = icon.shrink(icon.width() * 0.24);
        painter.circle_filled(
            pos2(
                inner.left() + inner.width() * 0.30,
                inner.top() + inner.height() * 0.30,
            ),
            (inner.width() * 0.11).max(1.5),
            pal.on_accent,
        );
        painter.add(Shape::convex_polygon(
            vec![
                pos2(inner.left() + 1.0, inner.bottom() - 1.0),
                pos2(inner.right() - 1.0, inner.bottom() - 1.0),
                pos2(inner.center().x + 1.0, inner.top() + inner.height() * 0.32),
            ],
            pal.on_accent,
            Stroke::NONE,
        ));

        let close_rect = Rect::from_center_size(
            pos2(header.right() - 24.0, header.center().y),
            Vec2::splat((h * 0.62).clamp(22.0, 32.0)),
        );
        let close_response = ui.interact(
            close_rect,
            ui.id().with("newzip_viewer_header_close"),
            Sense::click(),
        );
        if close_response.hovered() {
            painter.rect_filled(close_rect, CornerRadius::same(7), pal.hover);
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if close_response.clicked() {
            *close = true;
        }
        let xr = close_rect.shrink(close_rect.width() * 0.30);
        painter.line_segment(
            [xr.left_top(), xr.right_bottom()],
            Stroke::new(1.6_f32, pal.text_muted),
        );
        painter.line_segment(
            [xr.right_top(), xr.left_bottom()],
            Stroke::new(1.6_f32, pal.text_muted),
        );

        let text_left = icon.right() + 11.0;
        let text_right = close_rect.left() - 10.0;
        let title_rect = Rect::from_min_max(
            pos2(text_left, header.top() + 3.0),
            pos2(text_right.max(text_left + 10.0), header.center().y + 2.0),
        );
        let subtitle_rect = Rect::from_min_max(
            pos2(text_left, header.center().y + 1.0),
            pos2(text_right.max(text_left + 10.0), header.bottom() - 2.0),
        );

        let (file_name, dir) = self
            .items
            .get(self.current)
            .map(|item| split_name(&item.name))
            .unwrap_or(("图片", ""));
        let title_size = if h >= 44.0 { 16.5 } else { 13.0 };
        painter.with_clip_rect(title_rect).text(
            pos2(text_left, title_rect.center().y),
            Align2::LEFT_CENTER,
            file_name,
            FontId::proportional(title_size),
            pal.text,
        );

        let detail = if let Some(image) = &self.image {
            format!(
                "{}×{} · {} / {}",
                image.width,
                image.height,
                self.current + 1,
                self.items.len()
            )
        } else {
            format!("{} / {}", self.current + 1, self.items.len())
        };
        let status = self
            .error
            .as_deref()
            .or(self.notice.as_deref())
            .map(|text| {
                (
                    text,
                    if self.error.is_some() {
                        pal.error
                    } else {
                        pal.success
                    },
                )
            })
            .unwrap_or((detail.as_str(), pal.text_muted));
        let subtitle = if dir.is_empty() {
            status.0.to_owned()
        } else if status.0 == detail.as_str() {
            format!("{dir}  ·  {detail}")
        } else {
            status.0.to_owned()
        };
        if subtitle_rect.height() > 6.0 {
            painter.with_clip_rect(subtitle_rect).text(
                pos2(text_left, subtitle_rect.center().y),
                Align2::LEFT_CENTER,
                &subtitle,
                FontId::proportional(if h >= 44.0 { 12.0 } else { 10.5 }),
                status.1,
            );
        }

        painter.line_segment(
            [
                pos2(panel.left(), header.bottom() - 0.5),
                pos2(panel.right(), header.bottom() - 0.5),
            ],
            Stroke::new(1.0_f32, pal.border),
        );
    }

    fn paint_canvas(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        area: Rect,
        ctx: &egui::Context,
        pal: &Palette,
        fit: bool,
    ) {
        painter.rect_filled(area, CornerRadius::same(10), pal.surface);
        painter.rect_stroke(
            area,
            CornerRadius::same(10),
            Stroke::new(1.0_f32, pal.border),
            StrokeKind::Inside,
        );

        let view = Rect::from_min_max(
            pos2(area.left() + 10.0, area.top() + 8.0),
            pos2(area.right() - 10.0, area.bottom() - 8.0),
        );
        if view.width() <= 2.0 || view.height() <= 2.0 {
            return;
        }

        let response = ui.interact(
            view,
            ui.id().with("newzip_viewer_canvas"),
            Sense::click_and_drag(),
        );
        if response.double_clicked() {
            self.toggle_fullscreen(ctx);
        }

        if let Some(image) = &self.image {
            if response.hovered() {
                ctx.set_cursor_icon(if response.dragged_by(PointerButton::Primary) {
                    CursorIcon::Grabbing
                } else {
                    CursorIcon::Grab
                });
            }
            if response.dragged_by(PointerButton::Primary) {
                self.pan += response.drag_delta();
                let limit = view.size() * 2.0;
                self.pan.x = self.pan.x.clamp(-limit.x, limit.x);
                self.pan.y = self.pan.y.clamp(-limit.y, limit.y);
            }
            paint_image(
                painter,
                view,
                image,
                self.zoom.max(0.01),
                self.pan,
                self.rotation_q,
                fit,
            );
        } else if self.loading {
            let center = view.center();
            let spinner = Rect::from_center_size(center - vec2(0.0, 18.0), Vec2::splat(30.0));
            ui.put(spinner, egui::Spinner::new().size(28.0).color(pal.accent));
            painter.text(
                center + vec2(0.0, 22.0),
                Align2::CENTER_CENTER,
                "正在读取并解码图片…",
                FontId::proportional(13.0),
                pal.text_muted,
            );
        } else {
            let (text, color) = if let Some(error) = &self.error {
                (error.as_str(), pal.error)
            } else {
                ("没有可显示的图片", pal.text_muted)
            };
            let clipped = view.shrink2(vec2(16.0, 10.0));
            painter.with_clip_rect(clipped).text(
                view.center(),
                Align2::CENTER_CENTER,
                text,
                FontId::proportional(13.0),
                color,
            );
        }

        // 鼠标滚轮缩放：以指针为锚点，保持指针下的图像位置基本不动。
        if response.hovered()
            && let Some(pointer) = ctx.input(|i| i.pointer.hover_pos())
        {
            let scroll = ctx.input(|i| i.smooth_scroll_delta.y);
            if scroll.abs() > 0.01 {
                let old = self.zoom.max(0.01);
                let new = (old * (scroll * 0.0022).exp()).clamp(0.05, 24.0);
                let center = view.center();
                self.pan = pointer - center - (pointer - center - self.pan) * (new / old);
                self.zoom = new;
                let limit = view.size() * 2.0;
                self.pan.x = self.pan.x.clamp(-limit.x, limit.x);
                self.pan.y = self.pan.y.clamp(-limit.y, limit.y);
            }
        }
    }

    fn paint_bar(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        bar: Rect,
        ctx: &egui::Context,
        close: &mut bool,
        pal: &Palette,
    ) {
        painter.rect_filled(
            bar,
            CornerRadius {
                nw: 0,
                ne: 0,
                sw: 16,
                se: 16,
            },
            pal.panel,
        );
        painter.line_segment(
            [
                pos2(bar.left(), bar.top() + 0.5),
                pos2(bar.right(), bar.top() + 0.5),
            ],
            Stroke::new(1.0_f32, pal.border),
        );

        let inner = bar.shrink2(vec2(12.0, 6.0));
        if inner.width() <= 10.0 || inner.height() <= 4.0 {
            return;
        }
        let button_h = (inner.height() - 2.0).clamp(18.0, 30.0);
        let compact = inner.width() < 660.0;

        ui.scope_builder(UiBuilder::new().max_rect(inner), |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;

                if inner.width() >= 500.0 {
                    let zoom = (self.zoom.clamp(0.05, 24.0) * 100.0).round() as i32;
                    ui.label(
                        RichText::new(format!(
                            "{} / {}   ·   {}%",
                            self.current + 1,
                            self.items.len(),
                            zoom
                        ))
                        .size(12.0)
                        .color(pal.text_muted),
                    );
                    ui.add_space(2.0);
                }

                if action_button(
                    ui,
                    if compact { "‹" } else { "‹ 上一张" },
                    self.items.len() > 1,
                    button_h,
                    false,
                    pal,
                ) {
                    self.navigate(-1);
                    ctx.request_repaint();
                }
                if action_button(
                    ui,
                    if compact { "›" } else { "下一张 ›" },
                    self.items.len() > 1,
                    button_h,
                    false,
                    pal,
                ) {
                    self.navigate(1);
                    ctx.request_repaint();
                }
                if action_button(ui, "旋转", self.image.is_some(), button_h, false, pal) {
                    self.rotation_q = (self.rotation_q + 1) % 4;
                    self.zoom = 1.0;
                    self.pan = Vec2::ZERO;
                }
                if action_button(ui, "适应", self.image.is_some(), button_h, false, pal) {
                    self.zoom = 1.0;
                    self.pan = Vec2::ZERO;
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if action_button(ui, "关闭", true, button_h, true, pal) {
                        *close = true;
                    }
                    if action_button(
                        ui,
                        if compact { "另存" } else { "另存原文件" },
                        self.image.is_some(),
                        button_h,
                        false,
                        pal,
                    ) {
                        self.save_original(ctx);
                    }
                });
            });
        });
    }

    fn paint_password(&mut self, ctx: &egui::Context, pal: &Palette) {
        let screen = ctx.content_rect();
        egui::Area::new(egui::Id::new("newzip_viewer_password_scrim"))
            .order(Order::Foreground)
            .fixed_pos(screen.min)
            .movable(false)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
                // 密码卡叠在查看面板上，遮罩再压暗一档。
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::same(0),
                    Color32::from_rgba_unmultiplied(
                        pal.scrim.r(),
                        pal.scrim.g(),
                        pal.scrim.b(),
                        150,
                    ),
                );
            });

        let card_w = (screen.width() - 48.0).clamp(260.0, 420.0);
        let card_h = 214.0_f32.min((screen.height() - 24.0).max(150.0));
        let card = Rect::from_center_size(screen.center(), vec2(card_w, card_h));

        egui::Area::new(egui::Id::new("newzip_viewer_password_card"))
            .order(Order::Foreground)
            .fixed_pos(card.min)
            .movable(false)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(card.size(), Sense::hover());
                let painter = ui.painter().clone();
                painter.rect_filled(rect, CornerRadius::same(14), pal.bg);
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(14),
                    Stroke::new(1.0_f32, pal.border),
                    StrokeKind::Inside,
                );
                painter.rect_filled(
                    Rect::from_min_size(rect.min, vec2(rect.width(), 3.0)),
                    CornerRadius {
                        nw: 14,
                        ne: 14,
                        sw: 0,
                        se: 0,
                    },
                    pal.accent,
                );

                let content = rect.shrink2(vec2(20.0, 16.0));
                ui.scope_builder(UiBuilder::new().max_rect(content), |ui| {
                    ui.set_width(content.width());
                    ui.label(
                        RichText::new("压缩包已加密")
                            .size(17.0)
                            .strong()
                            .color(pal.text),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("请输入密码以读取该图片。密码只保留在本次查看期间。")
                            .size(12.0)
                            .color(pal.text_muted),
                    );
                    ui.add_space(9.0);
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.password_input)
                            .password(true)
                            .hint_text("压缩包密码")
                            .desired_width(content.width())
                            .margin(Margin::symmetric(9, 6)),
                    );
                    if self.password_focus {
                        edit.request_focus();
                        self.password_focus = false;
                    }
                    ui.add_space(9.0);
                    ui.horizontal(|ui| {
                        let submit = action_button(
                            ui,
                            "解密",
                            !self.password_input.is_empty(),
                            27.0,
                            true,
                            pal,
                        );
                        if submit {
                            self.submit_password(ctx);
                        }
                        if action_button(ui, "取消", true, 27.0, false, pal) {
                            self.password_open = false;
                            self.password_input.clear();
                        }
                    });
                });
            });
    }

    fn save_original(&mut self, ctx: &egui::Context) {
        let Some(image) = &self.image else {
            return;
        };
        let name = self
            .items
            .get(self.current)
            .map(|item| safe_file_name(&item.name))
            .unwrap_or_else(|| "image".to_owned());
        let Some(path) = crate::file_dialog()
            .set_title("另存原文件")
            .set_file_name(name)
            .save_file()
        else {
            return;
        };
        let bytes = image.bytes.clone();
        let result = write_new_file(&path, &bytes);
        match result {
            Ok(()) => {
                self.error = None;
                self.notice = Some(format!("已另存到 {}", path.display()));
            }
            Err(error) => {
                self.notice = None;
                self.error = Some(format!("{error:#}"));
            }
        }
        ctx.request_repaint();
    }
}

/// 支持的图片扩展名。大小写不敏感，条目名可带 `/` 或 `\` 目录。
///
/// `avif` 交给系统 WIC 解码（见 [`crate::wic`]）；系统没装 AVIF 解码器时
/// 查看器会显示明确原因，而不是把它当作普通文件。
pub fn supports(name: &str) -> bool {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let Some((_, extension)) = base.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif" | "tif" | "tiff" | "avif"
    )
}

fn build_items(files: &[Entry], order: &[usize], index: usize) -> (Vec<Item>, Option<usize>) {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for &i in order {
        if !seen.insert(i) {
            continue;
        }
        if let Some(item) = image_item(files, i) {
            items.push(item);
        }
    }

    // 正常情况下 index 一定在过滤顺序中；若 GUI 传入了过期顺序，至少仍
    // 打开用户点击的那张图片，而不是拒绝操作。
    if !seen.contains(&index)
        && let Some(item) = image_item(files, index)
    {
        items.push(item);
    }

    let current = items.iter().position(|item| item.index == index);
    (items, current)
}

fn image_item(files: &[Entry], index: usize) -> Option<Item> {
    let file = files.get(index)?;
    if file.is_dir || !supports(&file.name) {
        return None;
    }
    Some(Item {
        index,
        name: file.name.clone(),
    })
}

fn step_pos(pos: usize, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(((pos as isize + delta).rem_euclid(len as isize)) as usize)
}

fn split_name(name: &str) -> (&str, &str) {
    let trimmed = name.trim_end_matches(['/', '\\']);
    match trimmed.rsplit_once(['/', '\\']) {
        Some((dir, file)) if !file.is_empty() => (file, dir),
        _ => (trimmed, ""),
    }
}

fn safe_file_name(name: &str) -> String {
    let base = split_name(name).0;
    let mut out = String::with_capacity(base.len());
    for ch in base.chars() {
        if matches!(
            ch,
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'
        ) || ch.is_control()
        {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_end_matches(['.', ' ']).to_owned();
    if trimmed.is_empty() {
        "image".to_owned()
    } else {
        trimmed
    }
}

fn read_and_decode(
    archive: &Path,
    index: usize,
    password: Option<&str>,
) -> std::result::Result<(Vec<u8>, Decoded), Failure> {
    let result: Result<(Vec<u8>, Decoded)> = (|| {
        let bytes = newzip::read_entry(archive, index, password, MAX_FILE_BYTES)
            .with_context(|| format!("读取第 {} 个条目失败", index + 1))?;
        let decoded = decode_image(&bytes)?;
        Ok((bytes, decoded))
    })();

    result.map_err(|error| {
        let message = format!("{error:#}");
        Failure {
            needs_password: mentions_password(&message),
            message,
        }
    })
}

fn decode_image(bytes: &[u8]) -> Result<Decoded> {
    // AVIF 先走系统 WIC：`image` 的 AVIF 解码要额外打包 dav1d，体积与离线构建都
    // 不合适。识别失败（不是 AVIF）时继续走 `image` 的常规路径。
    if crate::wic::is_avif(bytes) {
        let (width, height, pixels) = crate::wic::decode(bytes, check_dimensions)?;
        return Ok(Decoded {
            width,
            height,
            pixels,
        });
    }

    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("无法识别图片格式")?;
    let (width, height) = reader.into_dimensions().context("无法读取图片尺寸")?;
    check_dimensions(width, height)?;

    let decoded = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("无法识别图片格式")?
        .decode()
        .context("图片解码失败")?;
    let rgba = decoded.to_rgba8();
    check_dimensions(rgba.width(), rgba.height())?;
    Ok(Decoded {
        width: rgba.width(),
        height: rgba.height(),
        pixels: rgba.into_raw(),
    })
}

fn check_dimensions(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("图片尺寸无效：{width}×{height}");
    }
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        bail!("图片尺寸 {width}×{height} 超过安全限制（单边最大 {MAX_DIMENSION} 像素）");
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_PIXELS {
        bail!("图片像素数 {pixels} 超过安全限制（最多 {MAX_PIXELS} 像素）");
    }
    Ok(())
}

fn mentions_password(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "encrypted",
        "encryption",
        "密码",
        "加密",
        "口令",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// 绘制图片。`fit`（查看与编辑 → 图片适应窗口）开启时等比缩到视口内；
/// 关闭时以 100% 像素大小为基准，滚轮缩放在此基础上继续生效。
fn paint_image(
    painter: &egui::Painter,
    view: Rect,
    image: &Shown,
    zoom: f32,
    pan: Vec2,
    rotation_q: u8,
    fit: bool,
) {
    let iw = image.width as f32;
    let ih = image.height as f32;
    if iw <= 0.0 || ih <= 0.0 {
        return;
    }
    let quarter = rotation_q % 4;
    let turned = quarter % 2 == 1;
    let effective_w = if turned { ih } else { iw };
    let effective_h = if turned { iw } else { ih };

    let base = if fit {
        ((view.width() - 16.0).max(1.0) / effective_w)
            .min((view.height() - 16.0).max(1.0) / effective_h)
    } else {
        // 1:1 像素：图像显示尺寸即解码尺寸（egui 点与图像像素 1:1 对齐）。
        1.0
    };
    let scale = (base * zoom).max(0.0001);
    let half_w = iw * scale * 0.5;
    let half_h = ih * scale * 0.5;

    let angle = quarter as f32 * std::f32::consts::FRAC_PI_2;
    let (sin, cos) = angle.sin_cos();
    let center = view.center() + pan;
    let local = [
        vec2(-half_w, -half_h),
        vec2(half_w, -half_h),
        vec2(half_w, half_h),
        vec2(-half_w, half_h),
    ];
    let uvs = [
        pos2(0.0, 0.0),
        pos2(1.0, 0.0),
        pos2(1.0, 1.0),
        pos2(0.0, 1.0),
    ];

    let mut mesh = egui::Mesh::with_texture(image.texture.id());
    for (offset, uv) in local.iter().zip(uvs) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: center
                + vec2(
                    offset.x * cos - offset.y * sin,
                    offset.x * sin + offset.y * cos,
                ),
            uv,
            // 纹理调制色保持纯白：图片本身不随主题变色。
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.with_clip_rect(view).add(Shape::mesh(mesh));
}

fn action_button(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    height: f32,
    primary: bool,
    pal: &Palette,
) -> bool {
    let (fill, stroke, text) = if primary {
        (pal.accent, Stroke::NONE, pal.on_accent)
    } else if enabled {
        (pal.bg, Stroke::new(1.0_f32, pal.border), pal.accent)
    } else {
        (pal.panel, Stroke::new(1.0_f32, pal.border), pal.text_muted)
    };
    let button = egui::Button::new(RichText::new(label).size(12.0).color(text))
        .fill(if primary && !enabled {
            pal.adapt(Color32::from_rgb(0xA9, 0xC4, 0xEE))
        } else {
            fill
        })
        .stroke(stroke)
        .corner_radius(CornerRadius::same(7))
        .min_size(vec2(0.0, height.max(18.0)));
    let response = ui.add_enabled(enabled, button);
    let response = if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    };
    response.clicked()
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| {
            format!(
                "无法创建文件（目标已存在或不可写，绝不覆盖）：{}",
                path.display()
            )
        })?;
    file.write_all(bytes)
        .with_context(|| format!("写入文件失败：{}", path.display()))?;
    let _ = file.sync_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool) -> Entry {
        Entry {
            name: name.to_owned(),
            size: 0,
            compressed_size: 0,
            method: "Stored".to_owned(),
            is_dir,
        }
    }

    fn tiny_bmp() -> Vec<u8> {
        let mut bytes = Vec::with_capacity(58);
        bytes.extend_from_slice(b"BM");
        bytes.extend_from_slice(&58_u32.to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(&54_u32.to_le_bytes());
        bytes.extend_from_slice(&40_u32.to_le_bytes());
        bytes.extend_from_slice(&1_i32.to_le_bytes());
        bytes.extend_from_slice(&1_i32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&24_u16.to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(&4_u32.to_le_bytes());
        bytes.extend_from_slice(&2835_i32.to_le_bytes());
        bytes.extend_from_slice(&2835_i32.to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 255, 0]);
        assert_eq!(bytes.len(), 58);
        bytes
    }

    #[test]
    fn supports_common_image_extensions_case_insensitively() {
        for name in [
            "a.jpg",
            "a.JPEG",
            "dir/a.png",
            r"dir\a.WebP",
            "a.bmp",
            "a.gif",
            "a.TIF",
            "a.tiff",
            "a.avif",
            "dir/a.AVIF",
        ] {
            assert!(supports(name), "应支持 {name}");
        }
        for name in ["a.txt", "a.png.txt", "a", "dir/", ".", "a.jpg/"] {
            assert!(!supports(name), "不应支持 {name}");
        }
    }

    #[test]
    fn order_skips_non_images_directories_and_duplicates() {
        let files = vec![
            entry("readme.txt", false),
            entry("sub/", true),
            entry("one.png", false),
            entry("two.jpg", false),
            entry("notes.txt", false),
            entry("three.gif", false),
        ];
        let order = vec![0, 2, 1, 3, 4, 5, 2, 99];
        let (items, current) = build_items(&files, &order, 2);

        let indexes: Vec<usize> = items.iter().map(|item| item.index).collect();
        assert_eq!(indexes, vec![2, 3, 5]);
        assert_eq!(current, Some(0));
        assert_eq!(items[0].name, "one.png");
    }

    #[test]
    fn navigation_follows_filtered_order_and_wraps() {
        let files = vec![
            entry("a.png", false),
            entry("b.txt", false),
            entry("c.jpg", false),
            entry("d.webp", false),
        ];
        let ctx = egui::Context::default();
        let mut viewer = Viewer::default();
        viewer.open(
            &ctx,
            PathBuf::from("images.zip"),
            &files,
            2,
            vec![0, 1, 2, 3],
        );

        assert!(viewer.is_open());
        assert_eq!(viewer.items.len(), 3);
        assert_eq!(viewer.items[viewer.current].index, 2);

        viewer.navigate(1);
        assert_eq!(viewer.items[viewer.current].index, 3);
        viewer.navigate(1);
        assert_eq!(viewer.items[viewer.current].index, 0);
        viewer.navigate(-1);
        assert_eq!(viewer.items[viewer.current].index, 3);
        viewer.navigate(-1);
        assert_eq!(viewer.items[viewer.current].index, 2);
    }

    #[test]
    fn starting_index_missing_from_order_is_still_opened() {
        let files = vec![entry("a.txt", false), entry("b.png", false)];
        let (items, current) = build_items(&files, &[0], 1);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].index, 1);
        assert_eq!(current, Some(0));
    }

    #[test]
    fn non_image_open_is_rejected() {
        let files = vec![entry("a.txt", false), entry("folder/", true)];
        let ctx = egui::Context::default();
        let mut viewer = Viewer::default();
        viewer.open(&ctx, PathBuf::from("images.zip"), &files, 0, vec![0, 1]);
        assert!(!viewer.is_open());
        assert!(viewer.items.is_empty());
    }

    #[test]
    fn stale_load_result_is_never_shown() {
        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        let mut viewer = Viewer {
            open: true,
            generation: 9,
            current: 0,
            loading: true,
            rx: Some(rx),
            ..Default::default()
        };

        tx.send(Reply {
            generation: 8,
            pos: 0,
            result: Ok((
                vec![1, 2, 3],
                Decoded {
                    width: 1,
                    height: 1,
                    pixels: vec![255, 0, 0, 255],
                },
            )),
        })
        .unwrap();
        viewer.poll(&ctx);

        assert!(!viewer.loading);
        assert!(viewer.rx.is_none());
        assert!(viewer.image.is_none(), "过期任务的结果绝不能展示");
    }

    #[test]
    fn decodes_small_image_to_rgba_and_exposes_dimensions() {
        let decoded = decode_image(&tiny_bmp()).unwrap();
        assert_eq!((decoded.width, decoded.height), (1, 1));
        assert_eq!(decoded.pixels.len(), 4);
        assert_eq!(&decoded.pixels[..3], &[255_u8, 0, 0]);
    }

    /// AVIF 的 `ftyp` 盒（只有盒头，没有任何图像数据）。
    fn bare_avif() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&16_u32.to_be_bytes());
        bytes.extend_from_slice(b"ftyp");
        bytes.extend_from_slice(b"avif");
        bytes
    }

    #[test]
    fn avif_entries_route_to_the_system_decoder_with_a_clear_error() {
        // 无论本机是否安装 AVIF 解码器，损坏的 AVIF 都必须给出指向 AVIF 的
        // 明确错误，不能落到「无法识别图片格式」或被当成其他格式解码。
        let error = match decode_image(&bare_avif()) {
            Ok(_) => panic!("损坏的 AVIF 必须报错"),
            Err(error) => error,
        };
        let message = format!("{error:#}");
        assert!(
            message.contains("AVIF") || message.contains("解码"),
            "错误应说明 AVIF 解码: {message}"
        );
    }

    #[test]
    fn real_avif_goes_through_the_viewer_decode_path() {
        // 真实样本只在构建目录里，缺失时跳过；样本是 4K，正好覆盖「大图」场景。
        let Ok(bytes) = std::fs::read("target/probe-avif/Summer_Nature_4k.avif") else {
            return;
        };
        match decode_image(&bytes) {
            Ok(decoded) => {
                assert_eq!((decoded.width, decoded.height), (3840, 2160));
                assert_eq!(decoded.pixels.len(), 3840 * 2160 * 4);
            }
            Err(error) => {
                // 系统没有 AVIF 解码器：错误必须指明这一点，而不是泛泛的失败。
                let message = format!("{error:#}");
                assert!(message.contains("AVIF"), "错误应指向 AVIF: {message}");
            }
        }
    }

    #[test]
    fn rejects_unsafe_dimensions_before_full_decode() {
        assert!(check_dimensions(0, 10).is_err());
        assert!(check_dimensions(10, 0).is_err());
        assert!(check_dimensions(MAX_DIMENSION + 1, 1).is_err());
        assert!(check_dimensions(1, MAX_DIMENSION + 1).is_err());
        assert!(check_dimensions(MAX_DIMENSION, MAX_DIMENSION).is_err());
        assert!(check_dimensions(640, 480).is_ok());
    }

    #[test]
    fn password_errors_are_detected_for_the_prompt() {
        for message in [
            "需要密码",
            "archive is encrypted",
            "Password required",
            "解压密码错误",
        ] {
            assert!(mentions_password(message), "应识别: {message}");
        }
        assert!(!mentions_password("CRC 校验失败"));
    }

    #[test]
    fn save_name_is_sanitized_but_keeps_the_original_extension() {
        assert_eq!(safe_file_name("dir/a.png"), "a.png");
        assert_eq!(safe_file_name(r"dir\bad:name?.jpg"), "bad_name_.jpg");
        assert_eq!(safe_file_name("trailing. "), "trailing");
        assert_eq!(safe_file_name("a/b/"), "b");
    }

    #[test]
    fn save_never_overwrites_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keep.bin");
        std::fs::write(&path, b"original").unwrap();
        assert!(write_new_file(&path, b"new").is_err());
        assert_eq!(
            std::fs::read(&path).unwrap().as_slice(),
            b"original".as_slice()
        );

        let fresh = dir.path().join("fresh.bin");
        write_new_file(&fresh, b"new").unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap().as_slice(), b"new".as_slice());
    }
}
