use super::*;

/// 首页两张卡片在拖放时突出的目标。
///
/// 判断只看拖入项的后缀，不做任何磁盘访问，因此拖动过程中界面不会被阻塞。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DragFocus {
    /// 没有拖入项：不突出任何卡片。
    None,
    /// 普通文件：突出压缩卡片。
    Pack,
    /// 常见压缩包：突出解压卡片。
    Extract,
    /// 无法判断（混合拖入或拿不到路径）：两张都突出。
    Both,
}

/// 常见压缩包后缀（不含点，忽略大小写）。
///
/// 只比对扩展名，不读取文件内容、不访问磁盘。
const COMMON_ARCHIVE_SUFFIXES: &[&str] = &[
    "zip", "zipx", "7z", "rar", "tar", "gz", "gzip", "tgz", "bz2", "bzip2", "tbz", "tbz2", "xz",
    "txz", "001", "cab", "iso", "udf", "jar", "apk", "war", "lzh", "lha",
];

/// 后缀是不是常见压缩包：只看扩展名，不访问磁盘。
fn is_archive_suffix(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            COMMON_ARCHIVE_SUFFIXES
                .iter()
                .any(|wanted| ext.eq_ignore_ascii_case(wanted))
        })
}

/// 按拖入路径判断该突出哪张卡片。
///
/// 全部是常见压缩包时突出解压卡片；都不是压缩包时突出压缩卡片；两者混合
/// 或拿不到路径时无法判断，两张都突出。
pub(super) fn drag_focus(paths: &[PathBuf]) -> DragFocus {
    if paths.is_empty() {
        return DragFocus::Both;
    }
    let archives = paths.iter().filter(|path| is_archive_suffix(path)).count();
    match archives {
        0 => DragFocus::Pack,
        count if count == paths.len() => DragFocus::Extract,
        _ => DragFocus::Both,
    }
}

/// 首页卡片的对角尺寸：宽度随窗口收缩，高度比原来更矮，插画与文字视觉居中。
pub(super) fn landing_card_size(full: Rect) -> Vec2 {
    let w = (full.width() * 0.32).clamp(260., 314.);
    let h = (full.height() * 0.40).clamp(236., 288.);
    vec2(w, h)
}

/// 首页两张卡片在未收起时的矩形：整卡可点，测试与命中判断都用它。
pub(super) fn landing_cards(full: Rect) -> [Rect; 2] {
    let size = landing_card_size(full);
    let mut cards = [Rect::ZERO; 2];
    for (i, card) in cards.iter_mut().enumerate() {
        let c = full.center() + vec2((size.x + 24.) * (i as f32 - 0.5), -14.);
        *card = Rect::from_center_size(c, size);
    }
    cards
}

/// 某张卡片在当前拖放状态下是否被突出。
///
/// 压缩包突出解压卡片，普通文件突出压缩卡片，无法判断时两张都突出。
pub(super) fn is_highlighted(focus: DragFocus, pack: bool) -> bool {
    match focus {
        DragFocus::None => false,
        DragFocus::Pack => pack,
        DragFocus::Extract => !pack,
        DragFocus::Both => true,
    }
}

fn illustration(p: &Painter, c: egui::Pos2, pack: bool, lift: f32) {
    let rgb = Color32::from_rgb;
    let at = |x, y| c + vec2(x, y);
    let poly = |pts: &[(f32, f32)], fill| {
        p.add(Shape::convex_polygon(
            pts.iter().map(|&(x, y)| at(x, y)).collect(),
            fill,
            Stroke::NONE,
        ));
    };
    let block = |x, y, w, h, r, fill| {
        p.rect_filled(Rect::from_min_size(at(x, y), vec2(w, h)), r, fill);
    };
    let (light, mid, deep) = if pack {
        (rgb(128, 194, 255), rgb(62, 137, 255), rgb(32, 86, 210))
    } else {
        (rgb(106, 230, 207), rgb(25, 193, 171), rgb(4, 133, 132))
    };
    let white = Color32::WHITE;
    p.add(egui::epaint::EllipseShape::filled(
        at(0., 46.),
        vec2(53., 6.),
        deep.gamma_multiply(0.10),
    ));
    for (x, y, s) in [(-70., -29., 5.), (69., 16., 4.), (52., -44., 3.)] {
        let pt = at(x, y - lift);
        p.line_segment(
            [pt - vec2(s, 0.), pt + vec2(s, 0.)],
            Stroke::new(2_f32, mid),
        );
        p.line_segment(
            [pt - vec2(0., s), pt + vec2(0., s)],
            Stroke::new(2_f32, mid),
        );
    }
    p.circle_filled(at(-62., 24.), 3., light);
    if pack {
        block(-51., -27., 45., 28., 7, deep);
        block(-51., -19., 101., 60., 8, deep);
        let y = -44. + lift;
        block(-34., y, 70., 65., 6, rgb(201, 224, 255));
        block(-39., y + 6., 78., 65., 6, white);
        for i in 0..2 {
            block(
                -28.,
                y + 15. + i as f32 * 8.,
                45. - i as f32 * 12.,
                4.,
                2,
                light,
            );
        }
        block(-50., -6., 104., 48., 8, mid);
        block(-50., -6., 104., 4., 2, light);
        for j in 0..6 {
            block(
                -4. + (j % 2) as f32 * 4.,
                -5. + j as f32 * 4.,
                4.,
                4.,
                1,
                white,
            );
        }
        block(-7., 17., 14., 16., 4, deep);
        block(-3., 24., 6., 5., 2, white);
    } else {
        poly(&[(-44., -6.), (0., -25.), (44., -6.), (0., 13.)], deep);
        let y = -51. - lift;
        block(-20., y, 40., 47., 5, white);
        block(-7., y + 7., 14., 16., 2, mid);
        poly(&[(-14., y + 21.), (14., y + 21.), (0., y + 34.)], mid);
        poly(&[(-44., -6.), (0., 13.), (0., 49.), (-44., 29.)], mid);
        poly(&[(0., 13.), (44., -6.), (44., 29.), (0., 49.)], deep);
        poly(&[(-44., -6.), (0., 13.), (-15., 26.), (-59., 7.)], light);
        poly(
            &[(0., 13.), (44., -6.), (59., 7.), (15., 26.)],
            rgb(88, 218, 198),
        );
    }
}

impl App {
    pub(crate) fn home_view(&mut self, ui: &mut egui::Ui) -> Option<String> {
        let full = ui.max_rect();
        let loaded = self.archive.is_some();
        let selected = loaded || self.jobs.active() || self.extra.has_inputs();
        if !loaded {
            if !selected {
                self.home.page = Page::Extract;
            } else if self.jobs.has_pack_draft() || self.extra.has_inputs() {
                self.home.page = Page::Pack;
            }
        }
        let dock = selected && self.options.show_sidebar;
        let t = ui
            .ctx()
            .animate_bool_with_time(ui.id().with("dock"), dock, 0.22);
        let rail = Rect::from_min_size(full.min, vec2(128., full.height()));
        let mut action = None;
        if selected {
            if dock && t >= 1. {
                ui.scope_builder(egui::UiBuilder::new().max_rect(rail), |ui| self.sidebar(ui));
            }
            if loaded {
                let mut body = full;
                if dock {
                    body.min.x = rail.right();
                }
                ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
                    action = self.workspace(ui);
                });
            }
        }
        if !selected || (dock && t < 1.) {
            action = self.landing(ui, rail, t).or(action);
        }
        action
    }

    fn landing(&self, ui: &mut egui::Ui, rail: Rect, t: f32) -> Option<String> {
        let skin = Skin::current(ui.ctx());
        let dark = theme::Palette::current(ui.ctx()).dark;
        let full = ui.max_rect();
        let p = ui.painter();
        let open = 1. - t;
        let rgb = Color32::from_rgb;
        let bg = if dark { skin.page } else { rgb(246, 249, 254) };
        p.rect_filled(full, 0, bg.gamma_multiply(open));
        let size = landing_card_size(full);
        let h = size.y;
        let mut action = None;
        // 拖入项只看路径后缀：拖动过程中不读磁盘，界面不会被阻塞。
        let (dragging, paths) = ui.input(|i| {
            let files = &i.raw.hovered_files;
            (
                !files.is_empty(),
                files
                    .iter()
                    .filter_map(|file| file.path.clone())
                    .collect::<Vec<_>>(),
            )
        });
        let focus = if dragging {
            drag_focus(&paths)
        } else {
            DragFocus::None
        };
        let cards = landing_cards(full);
        let dests = sidebar_cards(rail);
        for (i, dest) in dests.into_iter().enumerate() {
            let pack = i == 0;
            // 拖入压缩包时突出解压卡片，普通文件时突出压缩卡片，无法判断时两张都突出。
            let highlighted = is_highlighted(focus, pack);
            let id = ui.id().with(("landing", i));
            let start = cards[i];
            let c = start.center();
            let active = t <= 0. && ui.is_enabled();
            let area = ui.interact(
                start,
                id,
                if active {
                    Sense::click()
                } else {
                    Sense::hover()
                },
            );
            let hover = ui.ctx().animate_bool_with_time(
                id.with("hover"),
                active && (area.contains_pointer() || area.has_focus()),
                0.14,
            );
            let shift = vec2(0., -5. * hover * open);
            // 先上下错开并收窄，再让右卡跟进，避免两张卡片途中相互遮挡。
            let shrink = (t / 0.65).min(1.);
            let x = egui::lerp(c.x..=dest.center().x, if pack { t } else { t * t });
            let y = egui::lerp(c.y..=dest.center().y, shrink);
            let rect = Rect::from_center_size(
                pos2(x, y) + shift,
                start.size() * (1. - shrink) + dest.size() * shrink,
            );
            let c = rect.center();
            let tint = if pack {
                rgb(69, 136, 255)
            } else {
                rgb(12, 189, 164)
            };
            let edge = if highlighted {
                tint
            } else if hover > 0. {
                tint.gamma_multiply(0.55 + 0.4 * hover)
            } else {
                skin.hairline
            };
            for j in 1..=8 {
                let shadow = rect.expand(j as f32).translate(vec2(0., 5. + hover * 3.));
                p.rect_filled(shadow, 25, Color32::from_rgba_unmultiplied(28, 57, 104, 3));
            }
            // 拖入时突出目标卡片：淡淡的底色 + 主色描边 + 外发光。
            let fill = if highlighted {
                tint.gamma_multiply(if dark { 0.16 } else { 0.08 })
            } else {
                skin.card
            };
            p.rect_filled(rect, 22, fill);
            if highlighted {
                p.rect_stroke(
                    rect.expand(3.),
                    24,
                    Stroke::new(2.0_f32, tint.gamma_multiply(0.55)),
                    StrokeKind::Inside,
                );
            }
            p.rect_stroke(rect, 22, Stroke::new(1.2_f32, edge), StrokeKind::Inside);
            if t < 0.36 {
                let mut art = p.clone();
                art.set_opacity(1. - t / 0.36);
                // 插画与文字按卡片高度重新居中：插画略偏上，标题落在下方。
                let center = c - vec2(0., rect.height() * 0.13);
                art.circle_filled(
                    center,
                    70. + hover * 4.,
                    tint.gamma_multiply(if dark { 0.14 } else { 0.08 }),
                );
                illustration(&art, center, pack, 5. * hover);
            } else {
                let mut small = p.clone();
                small.set_opacity(((t - 0.36) / 0.15).min(1.));
                icon(
                    &small,
                    c - vec2(0., 12.),
                    if pack { 1 } else { 0 },
                    skin.accent,
                    1.9,
                );
            }
            p.text(
                c + vec2(0., rect.height() * 0.30),
                Align2::CENTER_CENTER,
                if pack { "压缩" } else { "解压" },
                FontId::proportional(16. + 10. * open),
                skin.ink,
            );
            // 首页卡片不再放内部按钮：整卡可点，压缩走混合输入选择器，解压走打开压缩包。
            if active {
                let resp = area.on_hover_cursor(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    action = Some(if pack { "pack_mixed" } else { "open" }.to_owned());
                }
            }
        }
        if t == 0. {
            p.text(
                full.center() + vec2(0., h / 2. + 26.),
                Align2::CENTER_CENTER,
                if dragging {
                    "松开以添加"
                } else {
                    "也可以将文件或文件夹拖到这里"
                },
                FontId::proportional(14.),
                skin.muted,
            );
        }
        action
    }
}
