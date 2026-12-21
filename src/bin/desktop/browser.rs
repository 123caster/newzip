//! Bandizip 风格的层级压缩包浏览器。
//!
//! 右侧是可排序、可筛选的紧凑表格或大图标网格（默认详细列表，可从路径栏右侧的
//! 下拉菜单切换），左侧是可拖宽的目录树。二者共享同一份由 `Entry::name` 合成的
//! 目录模型（含隐式目录），因此不会在根目录平铺。图标视图只用内置绘制图标，绝不
//! 解包缩略图；两种视图共用同一份可见行缓存与选择/右键/键盘/双击语义，大包都只
//! 渲染可见范围。目录模型达到层级或节点上限时会明确提示，绝不静默遗漏。

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use eframe::egui;
use eframe::egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Key, Margin, Order, Pos2, Rect,
    ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, pos2, vec2,
};
use newzip::Entry;

const WHITE: Color32 = Color32::WHITE;
const BORDER: Color32 = Color32::from_rgb(0xDF, 0xE6, 0xEE);
const NAVY: Color32 = Color32::from_rgb(0x1B, 0x2B, 0x3C);
const BODY: Color32 = Color32::from_rgb(0x2B, 0x35, 0x40);
const MUTED: Color32 = Color32::from_rgb(0x5E, 0x6E, 0x7E);
const BLUE: Color32 = Color32::from_rgb(0x1F, 0x6F, 0xEB);
const PALE_SELECTED: Color32 = Color32::from_rgb(0xD6, 0xE9, 0xFB);
const ROW_HOVER: Color32 = Color32::from_rgb(0xF0, 0xF7, 0xFE);
const STRIPE: Color32 = Color32::from_rgb(0xFC, 0xFE, 0xFF);
const SEPARATOR: Color32 = Color32::from_rgb(0xEC, 0xF1, 0xF7);
const FOLDER: Color32 = Color32::from_rgb(0xF2, 0xB4, 0x2A);
const FOLDER_EDGE: Color32 = Color32::from_rgb(0xD1, 0x93, 0x14);

/// 表格行高（舒适，兼顾 16px 文件名）。
const ROW_H: f32 = 27.0;
/// 表头行高。
const HEADER_H: f32 = 28.0;
/// 左树行高。
const TREE_H: f32 = 27.0;
/// 面包屑工具条高度。
const BAR_H: f32 = 34.0;
/// 底部状态栏高度。
const STATUS_H: f32 = 22.0;
/// 文件名 / 树节点字号。
const NAME_FONT: f32 = 16.0;
/// 表头字号。
const HEAD_FONT: f32 = 15.0;
/// 数值列字号。
const VALUE_FONT: f32 = 13.5;
/// 拖拽分隔条宽度。
const SPLIT_W: f32 = 6.0;
/// 树每层缩进。
const INDENT: f32 = 14.0;
/// 树折叠三角占位宽度。
const TRI_W: f32 = 14.0;
/// 节点数量上限，防止异常路径制造爆炸式模型。
const MAX_NODES: usize = 400_000;
/// 单条路径最多拆分的层级，防止深路径爆栈/爆内存。
const MAX_DEPTH: usize = 1024;
/// 图标视图单元格宽度（含间距）。
const TILE_W: f32 = 108.0;
/// 图标视图单元格高度：大图标 + 两行文件名。
const TILE_H: f32 = 106.0;
/// 图标视图大图标边长。
const TILE_ICON: f32 = 40.0;
/// 图标网格左右留白。
const GRID_PAD: f32 = 12.0;
/// 截断提醒条高度。
const WARN_H: f32 = 24.0;
/// 提醒条配色。
const WARN_BG: Color32 = Color32::from_rgb(0xFF, 0xF4, 0xE0);
const WARN_EDGE: Color32 = Color32::from_rgb(0xF0, 0xD2, 0x9A);
const WARN_INK: Color32 = Color32::from_rgb(0x8A, 0x5A, 0x00);

/// 可排序的列。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortKey {
    Name,
    Compressed,
    Size,
    Type,
    Method,
}

/// 右侧视图模式。详细列表保持默认，图标视图只画内置图标，不解包缩略图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewMode {
    Details,
    Icons,
}

impl ViewMode {
    fn label(self) -> &'static str {
        match self {
            Self::Details => "详细列表",
            Self::Icons => "大图标",
        }
    }
}

/// 详细表格里除名称外的可选列。名称列固定显示，保证每一行都有可读标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ColumnFlags {
    compressed: bool,
    size: bool,
    kind: bool,
    method: bool,
}

impl Default for ColumnFlags {
    fn default() -> Self {
        Self {
            compressed: true,
            size: true,
            kind: true,
            method: true,
        }
    }
}

impl ColumnFlags {
    fn visible(self, key: SortKey) -> bool {
        match key {
            SortKey::Name => true,
            SortKey::Compressed => self.compressed,
            SortKey::Size => self.size,
            SortKey::Type => self.kind,
            SortKey::Method => self.method,
        }
    }

    fn set(&mut self, key: SortKey, visible: bool) {
        match key {
            // 名称列不可隐藏：隐藏后整张表就没有可读的标识了。
            SortKey::Name => {}
            SortKey::Compressed => self.compressed = visible,
            SortKey::Size => self.size = visible,
            SortKey::Type => self.kind = visible,
            SortKey::Method => self.method = visible,
        }
    }
}

/// 选中项。目录用节点编号，文件用原始索引（时间戳等外部信息只认索引）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Sel {
    Dir(usize),
    File(usize),
}

/// 视图中的一行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowItem {
    /// “..” 返回上一级。
    Parent,
    /// 目录节点。
    Dir(usize),
    /// 文件：所属节点 + 原始索引。
    File { node: usize, idx: usize },
}

impl RowItem {
    fn as_sel(self) -> Option<Sel> {
        match self {
            RowItem::Parent => None,
            RowItem::Dir(node) => Some(Sel::Dir(node)),
            RowItem::File { idx, .. } => Some(Sel::File(idx)),
        }
    }
}

/// 目录模型节点（只存组件名与索引，不复制整条路径）。
#[derive(Clone, Debug)]
struct Node {
    name: String,
    parent: Option<usize>,
    dirs: Vec<usize>,
    files: Vec<usize>,
    dir_entry: Option<usize>,
    size: u64,
    csize: u64,
}

/// 左树中当前可见的一行。
#[derive(Clone, Copy, Debug)]
struct TreeRow {
    node: usize,
    depth: usize,
    children: bool,
    open: bool,
}

/// 一列表头定义，行与表头共用同一份宽度，保证对齐。
#[derive(Clone, Copy, Debug)]
struct Col {
    key: SortKey,
    label: &'static str,
    width: f32,
    right: bool,
}

/// 文件类型（只用于图标配色）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    Folder,
    Archive,
    Image,
    Doc,
    Sheet,
    Code,
    Audio,
    Video,
    Other,
}

fn file_kind(name: &str) -> FileKind {
    let ext = name
        .rsplit_once('.')
        .map(|(stem, ext)| if stem.is_empty() { "" } else { ext })
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" | "zst" | "cab" => FileKind::Archive,
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "svg" | "tif" | "tiff" => {
            FileKind::Image
        }
        "txt" | "md" | "pdf" | "doc" | "docx" | "rtf" | "log" | "epub" => FileKind::Doc,
        "xls" | "xlsx" | "csv" | "ods" => FileKind::Sheet,
        "rs" | "c" | "h" | "cpp" | "hpp" | "js" | "ts" | "json" | "toml" | "py" | "go" | "java"
        | "html" | "css" | "sh" | "bat" | "ps1" | "xml" | "yml" | "yaml" => FileKind::Code,
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" => FileKind::Audio,
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" => FileKind::Video,
        _ => FileKind::Other,
    }
}

fn kind_color(kind: FileKind) -> Color32 {
    match kind {
        FileKind::Folder => FOLDER,
        FileKind::Archive => BLUE,
        FileKind::Image => Color32::from_rgb(0x2E, 0xA0, 0x6B),
        FileKind::Doc => Color32::from_rgb(0x3B, 0x7B, 0xD8),
        FileKind::Sheet => Color32::from_rgb(0x1E, 0x9B, 0x5A),
        FileKind::Code => Color32::from_rgb(0x8A, 0x5A, 0xD8),
        FileKind::Audio => Color32::from_rgb(0xD8, 0x7A, 0x1E),
        FileKind::Video => Color32::from_rgb(0xC0, 0x45, 0x6E),
        FileKind::Other => Color32::from_rgb(0x7A, 0x8A, 0x99),
    }
}

fn kind_label(name: &str, is_dir: bool) -> String {
    if is_dir {
        return "文件夹".to_owned();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            format!("{} 文件", ext.to_ascii_uppercase())
        }
        _ => "文件".to_owned(),
    }
}

/// 拆分条目路径：兼容 `/` 与 `\`，丢弃空段、`.` 与 `..`（不可信路径不产生循环）。
fn split_path(name: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = Vec::new();
    for part in name.split(['/', '\\']) {
        match part {
            "" | "." | ".." => continue,
            other => {
                if parts.len() >= MAX_DEPTH {
                    break;
                }
                parts.push(other);
            }
        }
    }
    parts
}

/// 路径层级是否超过上限。只数到上限 +1 就停，避免为超长恶意路径做无谓工作。
fn exceeds_max_depth(name: &str) -> bool {
    let mut depth = 0usize;
    for part in name.split(['/', '\\']) {
        if matches!(part, "" | "." | "..") {
            continue;
        }
        depth += 1;
        if depth > MAX_DEPTH {
            return true;
        }
    }
    false
}

/// 千分位字节。
fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// 易读大小。
fn human_bytes(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut scaled = value as f64;
    let mut unit = 0;
    while scaled >= 1024.0 && unit + 1 < UNITS.len() {
        scaled /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value} B")
    } else {
        format!("{scaled:.1} {}", UNITS[unit])
    }
}

fn cmp_name(a: &str, b: &str) -> Ordering {
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
}

fn draw_folder(painter: &egui::Painter, rect: Rect) {
    let tab = Rect::from_min_size(
        pos2(rect.left() + 1.0, rect.top() + 2.0),
        vec2(rect.width() * 0.55, 4.0),
    );
    painter.rect_filled(tab, CornerRadius::same(1), FOLDER_EDGE);
    let body = Rect::from_min_max(
        pos2(rect.left() + 1.0, rect.top() + 5.0),
        pos2(rect.right() - 1.0, rect.bottom() - 1.0),
    );
    painter.rect_filled(body, CornerRadius::same(2), FOLDER);
    painter.rect_stroke(
        body,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, FOLDER_EDGE),
        StrokeKind::Inside,
    );
}

fn draw_archive(painter: &egui::Painter, rect: Rect) {
    painter.rect_filled(rect, CornerRadius::same(3), BLUE);
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, Color32::from_rgb(0x14, 0x4F, 0xB0)),
        StrokeKind::Inside,
    );
    for line in 0..3 {
        let y = rect.top() + 4.0 + line as f32 * 3.5;
        painter.line_segment(
            [pos2(rect.left() + 4.5, y), pos2(rect.right() - 4.5, y)],
            Stroke::new(1.0_f32, WHITE),
        );
    }
}

fn draw_file(painter: &egui::Painter, rect: Rect, kind: FileKind) {
    let color = kind_color(kind);
    painter.rect_filled(rect, CornerRadius::same(2), WHITE);
    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(1.0_f32, color.gamma_multiply(0.55)),
        StrokeKind::Inside,
    );
    let inner = Rect::from_min_max(
        pos2(rect.left() + 3.0, rect.top() + 3.0),
        pos2(rect.right() - 3.0, rect.bottom() - 3.0),
    );
    painter.rect_filled(
        Rect::from_min_max(inner.min, pos2(inner.right(), inner.top() + 3.0)),
        CornerRadius::ZERO,
        color,
    );
    painter.line_segment(
        [
            pos2(inner.left(), inner.top() + 6.0),
            pos2(inner.right(), inner.top() + 6.0),
        ],
        Stroke::new(1.0_f32, color.gamma_multiply(0.65)),
    );
}

fn draw_icon(painter: &egui::Painter, rect: Rect, kind: FileKind) {
    match kind {
        FileKind::Folder => draw_folder(painter, rect),
        FileKind::Archive => draw_archive(painter, rect),
        other => draw_file(painter, rect, other),
    }
}

fn draw_triangle(painter: &egui::Painter, rect: Rect, open: bool, color: Color32) {
    let center = rect.center();
    let points = if open {
        vec![
            pos2(center.x - 4.0, center.y - 2.0),
            pos2(center.x + 4.0, center.y - 2.0),
            pos2(center.x, center.y + 3.0),
        ]
    } else {
        vec![
            pos2(center.x - 2.0, center.y - 4.0),
            pos2(center.x + 3.0, center.y),
            pos2(center.x - 2.0, center.y + 4.0),
        ]
    };
    painter.add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
}

fn menu_item(ui: &mut Ui, text: &str, enabled: bool) -> bool {
    ui.add_enabled(
        enabled,
        egui::Button::new(egui::RichText::new(text).size(13.0).color(NAVY))
            .frame(false)
            .min_size(vec2(150.0, 24.0)),
    )
    .clicked()
}

fn signature(files: &[Entry]) -> (usize, usize, u64) {
    // O(1) 采样指纹：长度 + 缓冲区地址 + 首尾条目。外层换包/刷新会重置 Browser，
    // 因此不需要每帧遍历十万条目录项。
    let sample = match (files.first(), files.last()) {
        (Some(first), Some(last)) => first
            .size
            .wrapping_add(last.size)
            .wrapping_add(last.compressed_size)
            .wrapping_add(first.name.len() as u64)
            .wrapping_add(last.name.len() as u64),
        _ => 0,
    };
    (files.len(), files.as_ptr() as usize, sample)
}

fn child_dir(
    nodes: &mut Vec<Node>,
    maps: &mut HashMap<usize, HashMap<String, usize>>,
    parent: usize,
    name: &str,
) -> usize {
    if let Some(found) = maps.get(&parent).and_then(|map| map.get(name)) {
        return *found;
    }
    let id = nodes.len();
    nodes.push(Node {
        name: name.to_owned(),
        parent: Some(parent),
        dirs: Vec::new(),
        files: Vec::new(),
        dir_entry: None,
        size: 0,
        csize: 0,
    });
    nodes[parent].dirs.push(id);
    maps.entry(parent).or_default().insert(name.to_owned(), id);
    id
}

/// 层级浏览器状态。外层换包或刷新时整体重置即可。
pub(crate) struct Browser {
    archive: String,
    signature: (usize, usize, u64),
    nodes: Vec<Node>,
    root: usize,
    current: usize,
    expanded: HashSet<usize>,
    sel: BTreeSet<Sel>,
    anchor: Option<Sel>,
    cursor_row: Option<RowItem>,
    search: String,
    global: bool,
    focus_search: bool,
    sort: SortKey,
    asc: bool,
    /// 右侧视图：详细列表 / 大图标网格。
    view: ViewMode,
    /// 详细表格中可自定义显隐的列。
    columns: ColumnFlags,
    /// 因超过层级上限而被截断的条目数；>0 时必须显式提醒。
    depth_truncated: usize,
    /// 因超过节点数量上限而未收录的条目数；>0 时必须显式提醒。
    nodes_truncated: usize,
    /// 左树展开时是否触到行数护栏（正常不会发生，用于兜底提醒）。
    tree_overflow: Cell<bool>,
    exact_bytes: bool,
    tree_visible: bool,
    split: f32,
    rows: Vec<RowItem>,
    rows_dirty: bool,
    tree_rows: Vec<TreeRow>,
    tree_dirty: bool,
    scroll_reset: bool,
    tree_scroll_to: Option<usize>,
    open: Option<(usize, Vec<usize>)>,
    action: Option<&'static str>,
    menu: Option<(Pos2, RowItem)>,
}

impl Default for Browser {
    fn default() -> Self {
        Self {
            archive: String::new(),
            signature: (usize::MAX, 0, 0),
            nodes: Vec::new(),
            root: 0,
            current: 0,
            expanded: HashSet::new(),
            sel: BTreeSet::new(),
            anchor: None,
            cursor_row: None,
            search: String::new(),
            global: false,
            focus_search: false,
            sort: SortKey::Name,
            asc: true,
            view: ViewMode::Details,
            columns: ColumnFlags::default(),
            depth_truncated: 0,
            nodes_truncated: 0,
            tree_overflow: Cell::new(false),
            exact_bytes: true,
            tree_visible: true,
            split: 0.24,
            rows: Vec::new(),
            rows_dirty: true,
            tree_rows: Vec::new(),
            tree_dirty: true,
            scroll_reset: true,
            tree_scroll_to: None,
            open: None,
            action: None,
            menu: None,
        }
    }
}

impl Browser {
    /// 每帧调用：包或内容变化时重建模型，否则零拷贝复用。
    fn sync(&mut self, archive: &Path, files: &[Entry]) {
        let name = archive.to_string_lossy();
        let sig = signature(files);
        let renamed = self.archive.as_str() != &*name;
        if self.signature != sig || self.nodes.is_empty() || renamed {
            let owned = name.into_owned();
            self.rebuild(&owned, files);
            self.signature = sig;
        }
    }

    /// 由条目名合成目录树（含缺失的隐式目录），并聚合大小。
    fn rebuild(&mut self, archive: &str, files: &[Entry]) {
        let root_name = Path::new(archive)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| archive.to_owned());
        let mut nodes: Vec<Node> = vec![Node {
            name: root_name,
            parent: None,
            dirs: Vec::new(),
            files: Vec::new(),
            dir_entry: None,
            size: 0,
            csize: 0,
        }];
        let mut maps: HashMap<usize, HashMap<String, usize>> = HashMap::new();
        let mut depth_truncated = 0usize;
        let mut nodes_truncated = 0usize;
        for (idx, entry) in files.iter().enumerate() {
            if exceeds_max_depth(&entry.name) {
                depth_truncated += 1;
            }
            let comps = split_path(&entry.name);
            let Some((last, prefix)) = comps.split_last() else {
                continue;
            };
            let mut cur = 0usize;
            let mut overflow = false;
            for comp in prefix {
                if nodes.len() >= MAX_NODES {
                    overflow = true;
                    break;
                }
                cur = child_dir(&mut nodes, &mut maps, cur, comp);
            }
            if overflow || nodes.len() >= MAX_NODES {
                // 节点达到上限：整条条目不收录，但必须计数并在界面上明确提醒。
                nodes_truncated += 1;
                continue;
            }
            if entry.is_dir {
                // 只有真实目录条目才创建末级目录节点并绑定 dir_entry。
                let leaf = child_dir(&mut nodes, &mut maps, cur, last);
                if nodes[leaf].dir_entry.is_none() {
                    nodes[leaf].dir_entry = Some(idx);
                }
            } else {
                // 普通文件只是当前目录的直接文件：绝不能借 child_dir 生成同名文件夹，
                // 否则 README.md / *.png 会全变成目录且右侧索引错位。
                nodes[cur].files.push(idx);
            }
        }
        for node in &mut nodes {
            for &idx in &node.files {
                node.size = node.size.saturating_add(files[idx].size);
                node.csize = node.csize.saturating_add(files[idx].compressed_size);
            }
        }
        // 子节点编号总大于父节点，反向一遍即可自底向上聚合，无递归。
        let mut index = nodes.len();
        while index > 1 {
            index -= 1;
            let (size, csize) = (nodes[index].size, nodes[index].csize);
            if let Some(parent) = nodes[index].parent {
                nodes[parent].size = nodes[parent].size.saturating_add(size);
                nodes[parent].csize = nodes[parent].csize.saturating_add(csize);
            }
        }
        let mut index = 0;
        while index < nodes.len() {
            let mut kids = std::mem::take(&mut nodes[index].dirs);
            kids.sort_by(|&a, &b| cmp_name(&nodes[a].name, &nodes[b].name));
            nodes[index].dirs = kids;
            index += 1;
        }

        self.archive = archive.to_owned();
        self.nodes = nodes;
        self.root = 0;
        self.current = 0;
        self.depth_truncated = depth_truncated;
        self.nodes_truncated = nodes_truncated;
        self.tree_overflow.set(false);
        self.expanded.clear();
        self.expanded.insert(0);
        self.sel.clear();
        self.anchor = None;
        self.cursor_row = None;
        self.search.clear();
        self.rows.clear();
        self.rows_dirty = true;
        self.tree_dirty = true;
        self.scroll_reset = true;
        self.tree_scroll_to = None;
        self.open = None;
        self.action = None;
        self.menu = None;
    }

    fn ensure_rows(&mut self, files: &[Entry]) {
        if !self.rows_dirty {
            return;
        }
        self.rows = self.build_rows(files);
        self.rows_dirty = false;
    }

    fn ensure_tree(&mut self) {
        if !self.tree_dirty {
            return;
        }
        self.tree_rows = self.build_tree_rows();
        self.tree_dirty = false;
    }

    /// 只构建“当前层 / 搜索结果”的可见行；缓存后不再每帧遍历全部条目。
    fn build_rows(&self, files: &[Entry]) -> Vec<RowItem> {
        if self.nodes.is_empty() {
            return Vec::new();
        }
        let query = self.search.trim().to_lowercase();
        if self.global && !query.is_empty() {
            let mut out: Vec<RowItem> = Vec::new();
            for (node, item) in self.nodes.iter().enumerate() {
                for &idx in &item.files {
                    if files[idx].name.to_lowercase().contains(&query) {
                        out.push(RowItem::File { node, idx });
                    }
                }
            }
            out.sort_by(|a, b| match (a, b) {
                (RowItem::File { idx: left, .. }, RowItem::File { idx: right, .. }) => {
                    self.cmp_files(files, *left, *right)
                }
                _ => Ordering::Equal,
            });
            return out;
        }

        let node = self.current;
        let mut dirs = self.nodes[node].dirs.clone();
        dirs.retain(|&dir| {
            query.is_empty() || self.nodes[dir].name.to_lowercase().contains(&query)
        });
        dirs.sort_by(|&a, &b| self.cmp_dirs(a, b));

        let mut list = self.nodes[node].files.clone();
        list.retain(|&idx| query.is_empty() || files[idx].name.to_lowercase().contains(&query));
        list.sort_by(|&a, &b| self.cmp_files(files, a, b));

        let mut items: Vec<RowItem> = Vec::with_capacity(dirs.len() + list.len() + 1);
        if self.current != self.root {
            items.push(RowItem::Parent);
        }
        items.extend(dirs.into_iter().map(RowItem::Dir));
        items.extend(list.into_iter().map(|idx| RowItem::File { node, idx }));
        items
    }

    fn cmp_dirs(&self, a: usize, b: usize) -> Ordering {
        let (left, right) = (&self.nodes[a], &self.nodes[b]);
        let key = match self.sort {
            SortKey::Size => left.size.cmp(&right.size),
            SortKey::Compressed => left.csize.cmp(&right.csize),
            SortKey::Name | SortKey::Type | SortKey::Method => Ordering::Equal,
        };
        let ord = key.then_with(|| cmp_name(&left.name, &right.name));
        if self.asc { ord } else { ord.reverse() }
    }

    fn cmp_files(&self, files: &[Entry], a: usize, b: usize) -> Ordering {
        let (left, right) = (&files[a], &files[b]);
        let key = match self.sort {
            SortKey::Name => Ordering::Equal,
            SortKey::Compressed => left.compressed_size.cmp(&right.compressed_size),
            SortKey::Size => left.size.cmp(&right.size),
            SortKey::Type => cmp_name(
                &kind_label(&left.name, false),
                &kind_label(&right.name, false),
            ),
            SortKey::Method => cmp_name(&left.method, &right.method),
        };
        let ord = key.then_with(|| cmp_name(&left.name, &right.name));
        if self.asc { ord } else { ord.reverse() }
    }

    /// 逐层展开成扁平列表，供左树绘制（迭代实现，深路径不递归）。
    fn build_tree_rows(&self) -> Vec<TreeRow> {
        self.tree_overflow.set(false);
        if self.nodes.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<TreeRow> = Vec::new();
        let mut stack: Vec<(usize, usize)> = vec![(self.root, 0)];
        let mut guard = 0usize;
        while let Some((node, depth)) = stack.pop() {
            guard += 1;
            if guard > MAX_NODES {
                // 兜底：宁可少画，也绝不静默丢掉节点而不提示。
                self.tree_overflow.set(true);
                break;
            }
            let children = !self.nodes[node].dirs.is_empty();
            let open = self.expanded.contains(&node);
            out.push(TreeRow {
                node,
                depth,
                children,
                open,
            });
            if open && children {
                for &child in self.nodes[node].dirs.iter().rev() {
                    stack.push((child, depth + 1));
                }
            }
        }
        out
    }

    /// 节点的相对路径；根为空。
    fn node_path(&self, node: usize) -> String {
        if self.nodes.is_empty() {
            return String::new();
        }
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = node;
        let mut guard = 0usize;
        while cur != self.root {
            guard += 1;
            if guard > MAX_DEPTH + 4 {
                break;
            }
            parts.push(self.nodes[cur].name.as_str());
            match self.nodes[cur].parent {
                Some(parent) if parent < self.nodes.len() => cur = parent,
                _ => break,
            }
        }
        parts.reverse();
        parts.join("/")
    }

    fn path_chain(&self) -> Vec<usize> {
        let mut chain: Vec<usize> = Vec::new();
        let mut cur = self.current;
        let mut guard = 0usize;
        loop {
            chain.push(cur);
            guard += 1;
            if cur == self.root || guard > MAX_DEPTH + 4 {
                break;
            }
            match self.nodes[cur].parent {
                Some(parent) if parent < self.nodes.len() => cur = parent,
                _ => break,
            }
        }
        chain.reverse();
        chain
    }

    /// 目录 （含隐式目录）的全部原始索引。
    fn collect_subtree(&self, node: usize, out: &mut Vec<usize>) {
        let mut stack: Vec<usize> = vec![node];
        let mut guard = 0usize;
        while let Some(cur) = stack.pop() {
            guard += 1;
            if guard > MAX_NODES || cur >= self.nodes.len() {
                break;
            }
            if let Some(entry) = self.nodes[cur].dir_entry {
                out.push(entry);
            }
            out.extend_from_slice(&self.nodes[cur].files);
            stack.extend_from_slice(&self.nodes[cur].dirs);
        }
    }

    fn visible_files(&self) -> Vec<usize> {
        self.rows
            .iter()
            .filter_map(|row| match row {
                RowItem::File { idx, .. } => Some(*idx),
                _ => None,
            })
            .collect()
    }

    /// 展开节点及其全部祖先，使左树能跟随到该目录。
    fn reveal(&mut self, node: usize) {
        let mut cur = node;
        let mut guard = 0usize;
        loop {
            self.expanded.insert(cur);
            guard += 1;
            if guard > MAX_DEPTH + 4 {
                break;
            }
            match self.nodes.get(cur).and_then(|item| item.parent) {
                Some(parent) if parent != cur => cur = parent,
                _ => break,
            }
        }
        self.tree_dirty = true;
    }

    /// 切入目录：清空错位选择并把表格滚回顶部。
    fn enter(&mut self, node: usize) {
        self.current = node;
        self.sel.clear();
        self.anchor = None;
        self.cursor_row = None;
        self.rows_dirty = true;
        self.scroll_reset = true;
    }

    fn goto(&mut self, node: usize) {
        self.reveal(node);
        self.tree_scroll_to = Some(node);
        self.enter(node);
    }

    fn toggle_node(&mut self, node: usize) {
        if !self.expanded.remove(&node) {
            self.expanded.insert(node);
        }
        self.tree_dirty = true;
    }

    fn activate(&mut self, item: RowItem) {
        match item {
            RowItem::Parent => self.up(),
            RowItem::Dir(node) => self.goto(node),
            RowItem::File { idx, .. } => {
                let snapshot = self.visible_files();
                self.open = Some((idx, snapshot));
            }
        }
    }

    fn select_only(&mut self, item: RowItem) {
        self.sel.clear();
        if let Some(sel) = item.as_sel() {
            self.sel.insert(sel);
            self.anchor = Some(sel);
        }
        self.cursor_row = Some(item);
    }

    fn on_row_click(&mut self, index: usize, shift: bool, ctrl: bool) {
        let Some(item) = self.rows.get(index).copied() else {
            return;
        };
        let Some(sel) = item.as_sel() else {
            if !shift && !ctrl {
                self.sel.clear();
            }
            self.cursor_row = Some(item);
            return;
        };
        if shift {
            if let Some(anchor) = self.anchor {
                if let Some(start) = self
                    .rows
                    .iter()
                    .position(|row| row.as_sel() == Some(anchor))
                {
                    let (lo, hi) = if start <= index {
                        (start, index)
                    } else {
                        (index, start)
                    };
                    if !ctrl {
                        self.sel.clear();
                    }
                    for row in lo..=hi {
                        if let Some(sel) = self.rows.get(row).and_then(|item| item.as_sel()) {
                            self.sel.insert(sel);
                        }
                    }
                } else {
                    self.sel.clear();
                    self.sel.insert(sel);
                    self.anchor = Some(sel);
                }
            } else {
                self.sel.clear();
                self.sel.insert(sel);
                self.anchor = Some(sel);
            }
        } else if ctrl {
            if !self.sel.remove(&sel) {
                self.sel.insert(sel);
            }
            self.anchor = Some(sel);
        } else {
            self.sel.clear();
            self.sel.insert(sel);
            self.anchor = Some(sel);
        }
        self.cursor_row = Some(item);
    }

    fn on_query_changed(&mut self) {
        self.rows_dirty = true;
        self.sel.clear();
        self.anchor = None;
        self.cursor_row = None;
        self.scroll_reset = true;
    }

    fn set_sort(&mut self, key: SortKey) {
        if self.sort == key {
            self.asc = !self.asc;
        } else {
            self.sort = key;
            self.asc = true;
        }
        self.rows_dirty = true;
        self.sel.clear();
        self.anchor = None;
        self.cursor_row = None;
        self.scroll_reset = true;
    }

    fn size_text(&self, value: u64) -> String {
        if self.exact_bytes {
            thousands(value)
        } else {
            human_bytes(value)
        }
    }

    fn column_visible(&self, key: SortKey) -> bool {
        self.columns.visible(key)
    }

    /// 显示/隐藏详细列表中的一列。名称列不可隐藏；隐藏当前排序列时回落到名称排序。
    fn set_column_visible(&mut self, key: SortKey, visible: bool) {
        if key == SortKey::Name || self.column_visible(key) == visible {
            return;
        }
        self.columns.set(key, visible);
        if !visible && self.sort == key {
            self.sort = SortKey::Name;
            self.asc = true;
            self.rows_dirty = true;
            self.sel.clear();
            self.anchor = None;
            self.cursor_row = None;
            self.scroll_reset = true;
        }
    }

    #[cfg(test)]
    fn toggle_column(&mut self, key: SortKey) {
        self.set_column_visible(key, !self.column_visible(key));
    }

    /// 切换视图。两种视图共用可见行与选中状态，只把滚动位置归零避免跳动。
    fn set_view(&mut self, view: ViewMode) {
        if self.view == view {
            return;
        }
        self.view = view;
        self.scroll_reset = true;
    }

    /// 图标网格每行能放多少个单元格（至少 1 个）。
    fn grid_columns(&self, width: f32) -> usize {
        let usable = (width - GRID_PAD).max(TILE_W);
        ((usable / TILE_W).floor().max(1.0) as usize).max(1)
    }

    /// 图标网格的总行数（按可见行缓存计算，不额外遍历条目）。
    fn grid_rows(&self, width: f32) -> usize {
        self.rows.len().div_ceil(self.grid_columns(width))
    }

    /// 网格坐标 → 可见行下标与行内容；越过行尾或可见范围返回 `None`
    /// （大包只取可见块，绝不在这里做全量扫描）。
    fn tile_at(&self, row: usize, col: usize, cols: usize) -> Option<(usize, RowItem)> {
        if cols == 0 || col >= cols {
            return None;
        }
        let index = row.checked_mul(cols)?.checked_add(col)?;
        self.rows.get(index).copied().map(|item| (index, item))
    }

    /// 目录模型被上限截断时给出明确提示；没有截断返回 `None`。
    fn truncation_notice(&self) -> Option<String> {
        if self.depth_truncated == 0 && self.nodes_truncated == 0 && !self.tree_overflow.get() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if self.nodes_truncated > 0 {
            parts.push(format!(
                "目录节点达到 {MAX_NODES} 个上限，{} 个条目未收录",
                self.nodes_truncated
            ));
        }
        if self.depth_truncated > 0 {
            parts.push(format!(
                "{} 个条目的路径超过 {MAX_DEPTH} 层，只保留前 {MAX_DEPTH} 层",
                self.depth_truncated
            ));
        }
        if self.tree_overflow.get() {
            parts.push(format!("目录树展开超过 {MAX_NODES} 行，部分节点未显示"));
        }
        Some(format!(
            "⚠ {}；此处已明确提示，不再静默遗漏，请以解压结果为准",
            parts.join("；")
        ))
    }

    fn columns(&self, width: f32) -> Vec<Col> {
        if self.view != ViewMode::Details {
            return vec![Col {
                key: SortKey::Name,
                label: "名称",
                width: (width - 6.0).max(80.0),
                right: false,
            }];
        }
        let comp = (width * 0.17).clamp(84.0, 124.0);
        let size = (width * 0.16).clamp(80.0, 116.0);
        let show_comp = self.columns.compressed;
        let show_size = self.columns.size;
        // 窄窗口仍会自动收起类型/压缩方式，避免名称列被挤没。
        let show_type = self.columns.kind && width > 680.0;
        let show_method = self.columns.method && width > 800.0;
        let extra = (if show_comp { comp } else { 0.0 })
            + (if show_size { size } else { 0.0 })
            + (if show_type { 104.0 } else { 0.0 })
            + (if show_method { 108.0 } else { 0.0 });
        let mut cols = vec![Col {
            key: SortKey::Name,
            label: "名称",
            width: (width - extra - 6.0).max(140.0),
            right: false,
        }];
        if show_comp {
            cols.push(Col {
                key: SortKey::Compressed,
                label: "压缩后大小",
                width: comp,
                right: true,
            });
        }
        if show_size {
            cols.push(Col {
                key: SortKey::Size,
                label: "原始大小",
                width: size,
                right: true,
            });
        }
        if show_type {
            cols.push(Col {
                key: SortKey::Type,
                label: "类型",
                width: 104.0,
                right: false,
            });
        }
        if show_method {
            cols.push(Col {
                key: SortKey::Method,
                label: "压缩方式",
                width: 108.0,
                right: false,
            });
        }
        cols
    }
}

impl Browser {
    /// 当前选中项对应的原始索引：选中目录时包含自身与全部子孙（含隐式目录），不含父级。
    pub(crate) fn selection(&self) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        for sel in &self.sel {
            match *sel {
                Sel::File(idx) => out.push(idx),
                Sel::Dir(node) => {
                    if node < self.nodes.len() {
                        self.collect_subtree(node, &mut out);
                    }
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// 快速判断是否有选中项（供主界面启用按钮）。
    pub(crate) fn has_selection(&self) -> bool {
        !self.sel.is_empty()
    }

    /// 当前目录相对路径：根为空，其余用 `/` 分隔且无尾斜杠。
    pub(crate) fn current_dir(&self) -> String {
        if self.nodes.is_empty() {
            return String::new();
        }
        self.node_path(self.current)
    }

    pub(crate) fn up(&mut self) {
        if self.nodes.is_empty() {
            return;
        }
        let Some(parent) = self.nodes[self.current].parent else {
            return;
        };
        self.reveal(parent);
        self.tree_scroll_to = Some(parent);
        self.enter(parent);
    }

    /// 选中当前目录的全部可见项（不含“..”）。
    pub(crate) fn select_all(&mut self) {
        self.sel.clear();
        for row in &self.rows {
            if let Some(sel) = row.as_sel() {
                self.sel.insert(sel);
            }
        }
        self.anchor = None;
    }

    /// 反选当前目录的可见项。
    pub(crate) fn invert_selection(&mut self) {
        for row in &self.rows {
            let Some(sel) = row.as_sel() else {
                continue;
            };
            if !self.sel.remove(&sel) {
                self.sel.insert(sel);
            }
        }
        self.anchor = None;
    }

    pub(crate) fn focus_search(&mut self) {
        self.focus_search = true;
    }

    pub(crate) fn toggle_tree(&mut self) {
        self.tree_visible = !self.tree_visible;
    }

    /// 在详细列表与大图标视图之间切换（与路径栏右侧的视图下拉等价）。
    pub(crate) fn toggle_details(&mut self) {
        self.set_view(match self.view {
            ViewMode::Details => ViewMode::Icons,
            ViewMode::Icons => ViewMode::Details,
        });
    }

    pub(crate) fn toggle_global_search(&mut self) {
        self.global = !self.global;
        self.on_query_changed();
    }

    /// 在精确字节（千分位）与易读大小之间切换。
    pub(crate) fn toggle_sizes(&mut self) {
        self.exact_bytes = !self.exact_bytes;
    }

    /// 当前目录的直接文件数、直接子文件夹数。
    pub(crate) fn counts(&self) -> (usize, usize) {
        if self.nodes.is_empty() {
            return (0, 0);
        }
        let node = &self.nodes[self.current];
        (node.files.len(), node.dirs.len())
    }

    pub(crate) fn take_open(&mut self) -> Option<(usize, Vec<usize>)> {
        self.open.take()
    }

    /// 右键菜单动作：extract / delete / rename / copy / info。
    pub(crate) fn take_action(&mut self) -> Option<&'static str> {
        self.action.take()
    }

    /// 键盘移动光标：详细列表按行，图标网格按“每行单元格数”跨行。
    /// 两种视图共用同一份可见行，选中语义与鼠标点击一致。
    fn step_cursor(&mut self, delta: isize) {
        if self.rows.is_empty() || delta == 0 {
            return;
        }
        let current = self
            .cursor_row
            .and_then(|row| self.rows.iter().position(|item| *item == row));
        let last = self.rows.len() - 1;
        let next = match current {
            Some(index) => (index as isize + delta).clamp(0, last as isize) as usize,
            None if delta < 0 => last,
            None => 0,
        };
        let item = self.rows[next];
        if item.as_sel().is_some() {
            self.select_only(item);
        } else {
            // “..” 不是可选条目：只移动光标并清空选择。
            self.sel.clear();
            self.anchor = None;
            self.cursor_row = Some(item);
        }
    }

    fn handle_keys(&mut self, ui: &Ui, search_focus: bool, area: Rect) {
        if search_focus || !ui.rect_contains_pointer(area) {
            return;
        }
        let (enter, backspace, escape, up, down, left, right) = ui.input(|input| {
            (
                input.key_pressed(Key::Enter),
                input.key_pressed(Key::Backspace),
                input.key_pressed(Key::Escape),
                input.key_pressed(Key::ArrowUp),
                input.key_pressed(Key::ArrowDown),
                input.key_pressed(Key::ArrowLeft),
                input.key_pressed(Key::ArrowRight),
            )
        });
        if escape {
            self.sel.clear();
            self.anchor = None;
        }
        if backspace {
            self.up();
        }
        // 图标视图里上下移动一整行，左右移动一个单元格；详细列表只有上下有意义。
        let cols = if self.view == ViewMode::Icons {
            self.grid_columns(area.width())
        } else {
            1
        };
        if up {
            self.step_cursor(-(cols as isize));
        }
        if down {
            self.step_cursor(cols as isize);
        }
        if self.view == ViewMode::Icons && left {
            self.step_cursor(-1);
        }
        if self.view == ViewMode::Icons && right {
            self.step_cursor(1);
        }
        if !enter {
            return;
        }
        let target = self
            .cursor_row
            .filter(|row| self.rows.contains(row))
            .or_else(|| {
                self.sel.iter().next().and_then(|sel| match *sel {
                    Sel::Dir(node) => Some(RowItem::Dir(node)),
                    Sel::File(idx) => self
                        .rows
                        .iter()
                        .find(
                            |row| matches!(row, RowItem::File { idx: other, .. } if *other == idx),
                        )
                        .copied(),
                })
            });
        if let Some(item) = target {
            self.activate(item);
        }
    }

    fn status_ui(&self, ui: &Ui, rect: Rect) {
        let (files, dirs) = self.counts();
        let mut text = format!("{dirs} 个文件夹 · {files} 个文件");
        if !self.sel.is_empty() {
            text.push_str(&format!(" · 已选 {} 项", self.sel.len()));
        }
        if self.truncation_notice().is_some() {
            text.push_str(" · ⚠ 目录树已截断");
        }
        // 右下角不再重复计数：外层状态栏已经展示。
        let painter = ui.painter().clone();
        painter.text(
            pos2(rect.left() + 8.0, rect.center().y),
            Align2::LEFT_CENTER,
            text,
            FontId::proportional(12.0),
            MUTED,
        );
    }

    fn menu_ui(&mut self, ui: &Ui) {
        let Some((pos, item)) = self.menu else {
            return;
        };
        let ctx = ui.ctx().clone();
        let mut chosen: Option<&'static str> = None;
        let mut close = false;
        let has = item.as_sel().is_some();
        let area = egui::Area::new(egui::Id::new("nz-browser-menu"))
            .order(Order::Foreground)
            .fixed_pos(pos)
            .show(&ctx, |ui| {
                Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(150.0);
                    ui.spacing_mut().button_padding = vec2(8.0, 4.0);
                    if menu_item(ui, "解压选中", has) {
                        chosen = Some("extract");
                        close = true;
                    }
                    if menu_item(ui, "删除", has) {
                        chosen = Some("delete");
                        close = true;
                    }
                    if menu_item(ui, "重命名", has) {
                        chosen = Some("rename");
                        close = true;
                    }
                    ui.separator();
                    if menu_item(ui, "复制路径", has) {
                        chosen = Some("copy");
                        close = true;
                    }
                    if menu_item(ui, "属性", has) {
                        chosen = Some("info");
                        close = true;
                    }
                });
            });
        let rect = area.response.rect;
        let pressed = ctx.input(|input| input.pointer.any_click());
        let inside = ctx
            .pointer_interact_pos()
            .is_some_and(|pointer| rect.contains(pointer));
        if pressed && !inside {
            close = true;
        }
        if ctx.input(|input| input.key_pressed(Key::Escape)) {
            close = true;
        }
        if let Some(action) = chosen {
            self.action = Some(action);
            self.cursor_row = Some(item);
        }
        if close {
            self.menu = None;
        }
    }
}

impl Browser {
    pub(crate) fn show(&mut self, ui: &mut Ui, archive: &Path, files: &[Entry]) {
        self.sync(archive, files);
        self.ensure_rows(files);
        self.ensure_tree();
        let area = ui.available_rect_before_wrap();
        if area.width() < 80.0 || area.height() < 60.0 {
            return;
        }
        let _bg = ui.allocate_rect(area, Sense::hover());
        ui.painter().rect_filled(area, CornerRadius::ZERO, WHITE);

        let show_tree = self.tree_visible && area.width() > 380.0;
        let mut left_w = 0.0;
        if show_tree {
            left_w = (area.width() * self.split).clamp(150.0, (area.width() - 260.0).max(150.0));
            let left = Rect::from_min_size(area.min, vec2(left_w, area.height()));
            ui.scope_builder(UiBuilder::new().max_rect(left), |ui| {
                self.tree_ui(ui);
            });
            let split_rect =
                Rect::from_min_size(pos2(left.right(), area.top()), vec2(SPLIT_W, area.height()));
            let resp = ui.interact(split_rect, ui.id().with("nz-split"), Sense::drag());
            let pointer = resp
                .dragged()
                .then(|| ui.ctx().pointer_interact_pos())
                .flatten();
            if let Some(pointer) = pointer {
                self.split = ((pointer.x - area.left()) / area.width().max(1.0)).clamp(0.12, 0.6);
            }
            if resp.hovered() || resp.dragged() {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            }
            let color = if resp.hovered() || resp.dragged() {
                BLUE
            } else {
                SEPARATOR
            };
            ui.painter().rect_filled(
                Rect::from_min_size(
                    pos2(split_rect.center().x - 1.0, area.top()),
                    vec2(2.0, area.height()),
                ),
                CornerRadius::ZERO,
                color,
            );
            ui.painter().line_segment(
                [
                    pos2(left.right(), area.top()),
                    pos2(left.right(), area.bottom()),
                ],
                Stroke::new(1.0_f32, BORDER),
            );
        }
        let right = Rect::from_min_max(
            pos2(
                area.left() + left_w + if show_tree { SPLIT_W } else { 0.0 },
                area.top(),
            ),
            area.max,
        );
        ui.scope_builder(UiBuilder::new().max_rect(right), |ui| {
            self.right_ui(ui, files);
        });
        self.menu_ui(ui);
    }

    fn tree_ui(&mut self, ui: &mut Ui) {
        let area = ui.available_rect_before_wrap();
        if area.width() < 40.0 || area.height() < 30.0 {
            return;
        }
        ui.painter().rect_filled(area, CornerRadius::ZERO, WHITE);
        let head = Rect::from_min_size(area.min, vec2(area.width(), BAR_H));
        let archive_name = self
            .nodes
            .get(self.root)
            .map(|node| node.name.clone())
            .unwrap_or_default();
        ui.scope_builder(
            UiBuilder::new().max_rect(head.shrink2(vec2(10.0, 0.0))),
            |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(
                        egui::RichText::new(archive_name)
                            .size(15.0)
                            .color(NAVY)
                            .strong(),
                    );
                });
            },
        );
        ui.painter().line_segment(
            [
                pos2(area.left(), head.bottom()),
                pos2(area.right(), head.bottom()),
            ],
            Stroke::new(1.0_f32, SEPARATOR),
        );
        let body = Rect::from_min_max(pos2(area.left(), head.bottom()), area.max);
        let count = self.tree_rows.len();
        let mut scroll = ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt("nz-tree-scroll");
        let scroll_target = self
            .tree_scroll_to
            .take()
            .and_then(|target| self.tree_rows.iter().position(|row| row.node == target));
        if let Some(index) = scroll_target {
            let offset = (index as f32 * TREE_H - body.height() * 0.4).max(0.0);
            scroll = scroll.vertical_scroll_offset(offset);
        }
        ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
            scroll.show_rows(ui, TREE_H, count, |ui, range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.set_width(ui.available_width());
                let rows = std::mem::take(&mut self.tree_rows);
                for index in range {
                    if let Some(row) = rows.get(index).copied() {
                        self.tree_row_ui(ui, row);
                    }
                }
                self.tree_rows = rows;
            });
        });
    }

    fn tree_row_ui(&mut self, ui: &mut Ui, row: TreeRow) {
        let width = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(vec2(width, TREE_H), Sense::click());
        if !ui.is_rect_visible(rect) {
            return;
        }
        let is_current = row.node == self.current;
        let painter = ui.painter().clone();
        if is_current {
            painter.rect_filled(rect, CornerRadius::ZERO, PALE_SELECTED);
            painter.rect_filled(
                Rect::from_min_size(rect.min, vec2(2.0, rect.height())),
                CornerRadius::ZERO,
                BLUE,
            );
        } else if resp.hovered() {
            painter.rect_filled(rect, CornerRadius::ZERO, ROW_HOVER);
        }
        let x = rect.left() + 4.0 + row.depth as f32 * INDENT;
        let tri = Rect::from_min_size(pos2(x, rect.top()), vec2(TRI_W, TREE_H));
        if row.children {
            draw_triangle(
                &painter,
                tri,
                row.open,
                if is_current { BLUE } else { MUTED },
            );
        }
        let icon = Rect::from_min_size(pos2(x + TRI_W, rect.center().y - 8.0), vec2(16.0, 16.0));
        if row.node == self.root {
            draw_archive(&painter, icon);
        } else {
            draw_folder(&painter, icon);
        }
        let text_cell = Rect::from_min_max(
            pos2(icon.right() + 6.0, rect.top()),
            pos2(rect.right() - 6.0, rect.bottom()),
        );
        if text_cell.width() > 8.0 {
            let name = self.nodes[row.node].name.as_str();
            painter.with_clip_rect(text_cell).text(
                pos2(text_cell.left(), rect.center().y),
                Align2::LEFT_CENTER,
                name,
                FontId::proportional(NAME_FONT),
                if is_current { NAVY } else { BODY },
            );
        }
        if let (true, Some(pointer)) = (resp.clicked(), resp.interact_pointer_pos()) {
            if row.children && tri.contains(pointer) {
                self.toggle_node(row.node);
            } else if row.node != self.current {
                self.reveal(row.node);
                self.enter(row.node);
            }
        }
    }
}

impl Browser {
    fn right_ui(&mut self, ui: &mut Ui, files: &[Entry]) {
        let area = ui.available_rect_before_wrap();
        if area.width() < 40.0 || area.height() < 80.0 {
            return;
        }
        ui.painter().rect_filled(area, CornerRadius::ZERO, WHITE);

        let bar = Rect::from_min_size(area.min, vec2(area.width(), BAR_H));
        let search_focus = self.toolbar_ui(ui, bar);

        // 目录模型被上限截断时，在表格/网格上方常驻一条黄色提醒，绝不静默。
        // 极矮的窗口放不下提醒条时优先保证列表本身可见，状态栏仍会提示截断。
        let mut top = bar.bottom();
        if let Some(notice) = self.truncation_notice().filter(|_| area.height() > 200.0) {
            let warn = Rect::from_min_size(pos2(area.left(), top), vec2(area.width(), WARN_H));
            ui.painter().rect_filled(warn, CornerRadius::ZERO, WARN_BG);
            ui.painter().line_segment(
                [warn.left_bottom(), warn.right_bottom()],
                Stroke::new(1.0_f32, WARN_EDGE),
            );
            ui.painter()
                .with_clip_rect(warn.shrink2(vec2(8.0, 0.0)))
                .text(
                    pos2(warn.left() + 8.0, warn.center().y),
                    Align2::LEFT_CENTER,
                    notice,
                    FontId::proportional(12.0),
                    WARN_INK,
                );
            top = warn.bottom();
        }

        // 图标视图不画表头；详细列表的表头与行共用同一份列定义，保证对齐。
        let cols = self.columns(area.width());
        let header_h = if self.view == ViewMode::Details {
            HEADER_H
        } else {
            0.0
        };
        if header_h > 0.0 {
            let header = Rect::from_min_size(pos2(area.left(), top), vec2(area.width(), header_h));
            self.header_ui(ui, header, &cols);
        }
        let list_top = top + header_h;

        let status_h = if area.height() > 160.0 { STATUS_H } else { 0.0 };
        let rows_rect = Rect::from_min_max(
            pos2(area.left(), list_top),
            pos2(area.right(), area.bottom() - status_h),
        );
        ui.scope_builder(UiBuilder::new().max_rect(rows_rect), |ui| {
            self.rows_ui(ui, files, &cols);
        });
        ui.painter().line_segment(
            [
                pos2(area.left(), rows_rect.bottom()),
                pos2(area.right(), rows_rect.bottom()),
            ],
            Stroke::new(1.0_f32, SEPARATOR),
        );
        if status_h > 0.0 {
            let status = Rect::from_min_max(pos2(area.left(), rows_rect.bottom()), area.max);
            self.status_ui(ui, status);
        }
        self.handle_keys(ui, search_focus, rows_rect);
    }

    fn toolbar_ui(&mut self, ui: &mut Ui, rect: Rect) -> bool {
        let mut search_focus = false;
        let inner = rect.shrink2(vec2(8.0, 4.0));
        if inner.width() < 60.0 {
            return false;
        }
        // 右侧固定留给“视图/列”下拉与搜索框；剩余空间给“上一级”和面包屑。
        let wanted = if self.view == ViewMode::Details {
            172.0f32
        } else {
            100.0f32
        };
        let controls_w = wanted.min(inner.width() * 0.45);
        let controls = Rect::from_min_size(
            pos2(inner.right() - controls_w, inner.center().y - 13.0),
            vec2(controls_w, 26.0),
        );
        let search_w = (inner.width() * 0.28)
            .clamp(96.0, 220.0)
            .min((controls.left() - inner.left() - 84.0).max(24.0));
        let search_rect = Rect::from_min_size(
            pos2(controls.left() - 8.0 - search_w, inner.center().y - 13.0),
            vec2(search_w, 26.0),
        );
        let left = Rect::from_min_max(
            inner.min,
            pos2((search_rect.left() - 10.0).max(inner.left()), inner.max.y),
        );
        ui.scope_builder(UiBuilder::new().max_rect(left), |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 0.0);
                let can_up = !self.nodes.is_empty() && self.current != self.root;
                let up_color = if can_up {
                    NAVY
                } else {
                    Color32::from_gray(0xB4)
                };
                let up = ui
                    .add(
                        egui::Button::new(egui::RichText::new("↑").size(15.0).color(up_color))
                            .frame(false)
                            .min_size(vec2(26.0, 22.0)),
                    )
                    .on_hover_text("上一级（Backspace）");
                if up.clicked() && can_up {
                    self.up();
                }
                self.breadcrumb_ui(ui);
            });
        });

        // 搜索框：明显的浅灰边框，避免和背景混在一起。
        ui.painter()
            .rect_filled(search_rect, CornerRadius::same(4), WHITE);
        ui.painter().rect_stroke(
            search_rect,
            CornerRadius::same(4),
            Stroke::new(1.0_f32, BORDER),
            StrokeKind::Inside,
        );
        let hint = if self.global {
            "全局搜索（输入关键词）"
        } else {
            "搜索当前文件夹"
        };
        let edit_rect = search_rect.shrink2(vec2(8.0, 3.0));
        ui.scope_builder(UiBuilder::new().max_rect(edit_rect), |ui| {
            let resp = ui.add_sized(
                vec2(edit_rect.width(), edit_rect.height()),
                TextEdit::singleline(&mut self.search)
                    .hint_text(
                        egui::RichText::new(hint)
                            .size(13.0)
                            .color(Color32::from_gray(0x9A)),
                    )
                    .font(FontId::proportional(14.0))
                    .frame(false)
                    .margin(Margin::symmetric(2, 2)),
            );
            if self.focus_search {
                resp.request_focus();
                self.focus_search = false;
            }
            search_focus = resp.has_focus();
            if resp.changed() {
                self.on_query_changed();
            }
        });

        // 路径栏右侧：视图下拉 + 详细列表的列显隐菜单。
        ui.scope_builder(UiBuilder::new().max_rect(controls), |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 0.0);
                ui.style_mut().visuals.override_text_color = Some(NAVY);
                self.view_menu_ui(ui);
                if self.view == ViewMode::Details {
                    self.columns_menu_ui(ui);
                }
            });
        });
        search_focus
    }

    /// 视图下拉：详细列表 / 大图标。两种模式共用同一份行缓存与选择语义。
    fn view_menu_ui(&mut self, ui: &mut Ui) {
        let selected = self.view;
        let mut chosen: Option<ViewMode> = None;
        let _ = ui.menu_button(
            egui::RichText::new(format!("{} ▾", selected.label()))
                .size(13.0)
                .color(NAVY),
            |ui| {
                ui.set_min_width(158.0);
                for mode in [ViewMode::Details, ViewMode::Icons] {
                    let mut text = egui::RichText::new(mode.label()).size(13.0).color(NAVY);
                    if mode == selected {
                        text = text.strong();
                    }
                    let resp = ui.add(
                        egui::Button::new(text)
                            .frame(false)
                            .min_size(vec2(146.0, 24.0)),
                    );
                    if resp.clicked() {
                        chosen = Some(mode);
                        ui.close();
                    }
                }
                ui.separator();
                ui.label(
                    egui::RichText::new("缩略图不解包，沿用内置图标")
                        .size(11.5)
                        .color(MUTED),
                );
            },
        );
        if let Some(mode) = chosen {
            self.set_view(mode);
        }
    }

    /// 列显隐下拉：名称列固定，其余列可勾选；窄窗口仍会自动收起部分列。
    fn columns_menu_ui(&mut self, ui: &mut Ui) {
        let _ = ui.menu_button(egui::RichText::new("列 ▾").size(13.0).color(NAVY), |ui| {
            ui.set_min_width(178.0);
            for (key, label) in [
                (SortKey::Compressed, "压缩后大小"),
                (SortKey::Size, "原始大小"),
                (SortKey::Type, "类型"),
                (SortKey::Method, "压缩方式"),
            ] {
                let mut on = self.columns.visible(key);
                if ui
                    .checkbox(&mut on, egui::RichText::new(label).size(13.0).color(NAVY))
                    .changed()
                {
                    self.set_column_visible(key, on);
                }
            }
            ui.separator();
            ui.label(
                egui::RichText::new("名称列固定显示；窗口较窄时自动收起类型/压缩方式")
                    .size(11.5)
                    .color(MUTED),
            );
        });
    }

    fn breadcrumb_ui(&mut self, ui: &mut Ui) {
        let chain = self.path_chain();
        if chain.is_empty() {
            return;
        }
        let mut target: Option<usize> = None;
        let root_name = self.nodes[self.root].name.clone();
        ui.spacing_mut().item_spacing.x = 6.0;
        let start = chain.len().saturating_sub(6);
        if start > 0 {
            ui.label(egui::RichText::new("…").size(14.0).color(MUTED));
        }
        for (index, node) in chain.iter().enumerate().skip(start) {
            if index > 0 {
                ui.label(egui::RichText::new(">").size(13.0).color(MUTED));
            }
            let last = index + 1 == chain.len();
            let name = if *node == self.root {
                root_name.clone()
            } else {
                self.nodes[*node].name.clone()
            };
            let mut text =
                egui::RichText::new(name)
                    .size(14.0)
                    .color(if last { NAVY } else { BLUE });
            if last {
                text = text.strong();
            }
            let resp = ui.add(
                egui::Label::new(text)
                    .sense(Sense::click())
                    .selectable(false),
            );
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if resp.clicked() && !last {
                target = Some(*node);
            }
        }
        if let Some(node) = target {
            self.goto(node);
        }
    }

    fn header_ui(&mut self, ui: &mut Ui, rect: Rect, cols: &[Col]) {
        ui.painter().rect_filled(
            rect,
            CornerRadius::ZERO,
            Color32::from_rgb(0xF7, 0xFA, 0xFD),
        );
        ui.painter().line_segment(
            [rect.left_bottom(), rect.right_bottom()],
            Stroke::new(1.0_f32, BORDER),
        );
        let mut x = rect.left();
        let mut target: Option<SortKey> = None;
        for (index, col) in cols.iter().enumerate() {
            let cell = Rect::from_min_size(pos2(x, rect.top()), vec2(col.width, rect.height()));
            let resp = ui.interact(cell, ui.id().with(("nz-head", index)), Sense::click());
            let active = col.key == self.sort;
            let color = if active { BLUE } else { MUTED };
            let mut label = col.label.to_owned();
            if active {
                label.push(if self.asc { '▲' } else { '▼' });
            }
            let anchor = if col.right {
                pos2(cell.right() - 6.0, cell.center().y)
            } else {
                pos2(cell.left() + 8.0, cell.center().y)
            };
            ui.painter().with_clip_rect(cell).text(
                anchor,
                if col.right {
                    Align2::RIGHT_CENTER
                } else {
                    Align2::LEFT_CENTER
                },
                label,
                FontId::proportional(HEAD_FONT),
                color,
            );
            if !col.right {
                ui.painter().line_segment(
                    [cell.right_bottom(), cell.right_top()],
                    Stroke::new(1.0_f32, SEPARATOR),
                );
            }
            if resp.clicked() {
                target = Some(col.key);
            }
            x += col.width;
        }
        if let Some(key) = target {
            self.set_sort(key);
        }
    }

    fn rows_ui(&mut self, ui: &mut Ui, files: &[Entry], cols: &[Col]) {
        if self.rows.is_empty() {
            self.empty_hint(ui);
            return;
        }
        if self.view == ViewMode::Icons {
            let width = ui.available_width();
            self.icons_ui(ui, files, width);
            return;
        }
        let count = self.rows.len();
        let mut scroll = ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt("nz-rows-scroll");
        if self.scroll_reset {
            scroll = scroll.vertical_scroll_offset(0.0);
            self.scroll_reset = false;
        }
        scroll.show_rows(ui, ROW_H, count, |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let width = ui.available_width();
            ui.set_width(width);
            for index in range {
                let Some(item) = self.rows.get(index).copied() else {
                    break;
                };
                self.row_ui(ui, index, item, cols, files);
            }
        });
    }

    fn empty_hint(&self, ui: &Ui) {
        let area = ui.available_rect_before_wrap();
        let hint = if self.search.trim().is_empty() {
            "空文件夹"
        } else {
            "没有匹配项"
        };
        ui.painter().text(
            pos2(area.center().x, area.top() + 32.0),
            Align2::CENTER_CENTER,
            hint,
            FontId::proportional(14.0),
            Color32::from_gray(0x9A),
        );
    }

    /// 图标网格：与表格共用可见行，按整行虚拟化，大包只绘制可见块。
    fn icons_ui(&mut self, ui: &mut Ui, files: &[Entry], width: f32) {
        let cols = self.grid_columns(width);
        let rows = self.grid_rows(width);
        let mut scroll = ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt("nz-icons-scroll");
        if self.scroll_reset {
            scroll = scroll.vertical_scroll_offset(0.0);
            self.scroll_reset = false;
        }
        scroll.show_rows(ui, TILE_H, rows, |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let width = ui.available_width();
            ui.set_width(width);
            for grid_row in range {
                let (strip, _) = ui.allocate_exact_size(vec2(width, TILE_H), Sense::hover());
                if !ui.is_rect_visible(strip) {
                    continue;
                }
                for col in 0..cols {
                    let Some((index, item)) = self.tile_at(grid_row, col, cols) else {
                        break;
                    };
                    let rect = Rect::from_min_size(
                        pos2(strip.left() + col as f32 * TILE_W, strip.top()),
                        vec2(TILE_W, TILE_H),
                    );
                    self.tile_ui(ui, index, item, rect, files);
                }
            }
        });
    }

    fn tile_ui(&mut self, ui: &mut Ui, index: usize, item: RowItem, rect: Rect, files: &[Entry]) {
        let cell = rect.shrink2(vec2(2.0, 2.0));
        let resp = ui.interact(cell, ui.id().with(("nz-tile", index)), Sense::click());
        if !ui.is_rect_visible(cell) {
            return;
        }
        let selected = item.as_sel().is_some_and(|sel| self.sel.contains(&sel));
        let painter = ui.painter().clone();
        if selected {
            painter.rect_filled(cell, CornerRadius::same(5), PALE_SELECTED);
            painter.rect_stroke(
                cell,
                CornerRadius::same(5),
                Stroke::new(1.0_f32, BLUE.gamma_multiply(0.5)),
                StrokeKind::Inside,
            );
        } else if resp.hovered() {
            painter.rect_filled(cell, CornerRadius::same(5), ROW_HOVER);
        }

        let (kind, label, color) = self.row_label(item, files);
        let icon = Rect::from_center_size(
            pos2(cell.center().x, cell.top() + 8.0 + TILE_ICON * 0.5),
            vec2(TILE_ICON, TILE_ICON),
        );
        draw_icon(&painter, icon, kind);
        let text_rect = Rect::from_min_size(
            pos2(cell.left() + 4.0, icon.bottom() + 5.0),
            vec2((cell.width() - 8.0).max(0.0), 34.0),
        );
        if text_rect.width() > 8.0 {
            let ink = if selected { NAVY } else { color };
            let galley = painter.layout(
                label.clone(),
                FontId::proportional(12.5),
                ink,
                text_rect.width(),
            );
            let text_pos = pos2(
                text_rect.center().x - galley.size().x * 0.5,
                text_rect.top(),
            );
            painter
                .with_clip_rect(text_rect)
                .galley(text_pos, galley, ink);
        }

        self.item_interaction(ui, &resp, index, item);
        let _ = resp.on_hover_text(label);
    }

    fn row_ui(&mut self, ui: &mut Ui, index: usize, item: RowItem, cols: &[Col], files: &[Entry]) {
        let width = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(vec2(width, ROW_H), Sense::click());
        if !ui.is_rect_visible(rect) {
            return;
        }
        let selected = item.as_sel().is_some_and(|sel| self.sel.contains(&sel));
        let background = if selected {
            PALE_SELECTED
        } else if resp.hovered() {
            ROW_HOVER
        } else if index % 2 == 1 {
            STRIPE
        } else {
            WHITE
        };
        let painter = ui.painter().clone();
        painter.rect_filled(rect, CornerRadius::ZERO, background);

        let name_width = cols.first().map_or(rect.width(), |col| col.width);
        let name_cell = Rect::from_min_size(rect.min, vec2(name_width, rect.height()));
        let (kind, label, color) = self.row_label(item, files);
        let icon = Rect::from_min_size(
            pos2(name_cell.left() + 6.0, rect.center().y - 8.0),
            vec2(16.0, 16.0),
        );
        draw_icon(&painter, icon, kind);
        let text_cell = Rect::from_min_max(
            pos2(icon.right() + 7.0, rect.top()),
            pos2(name_cell.right() - 4.0, rect.bottom()),
        );
        if text_cell.width() > 8.0 {
            painter.clone().with_clip_rect(text_cell).text(
                pos2(text_cell.left(), rect.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(NAME_FONT),
                if selected { NAVY } else { color },
            );
        }

        let mut x = name_cell.right();
        for col in cols.iter().skip(1) {
            let cell = Rect::from_min_size(pos2(x, rect.top()), vec2(col.width, rect.height()));
            let (text, tint) = match (col.key, item) {
                (SortKey::Compressed, RowItem::File { idx, .. }) => {
                    (self.size_text(files[idx].compressed_size), MUTED)
                }
                (SortKey::Size, RowItem::File { idx, .. }) => {
                    (self.size_text(files[idx].size), NAVY)
                }
                (SortKey::Compressed, _) | (SortKey::Size, _) => (String::new(), MUTED),
                (SortKey::Type, RowItem::File { idx, .. }) => {
                    (kind_label(&files[idx].name, false), MUTED)
                }
                (SortKey::Type, _) => (String::from("文件夹"), MUTED),
                (SortKey::Method, RowItem::File { idx, .. }) => {
                    let method = files[idx].method.trim();
                    (
                        if method.is_empty() {
                            String::from("-")
                        } else {
                            method.to_owned()
                        },
                        MUTED,
                    )
                }
                (SortKey::Method, _) => (String::new(), MUTED),
                (SortKey::Name, _) => (String::new(), MUTED),
            };
            if !text.is_empty() && cell.width() > 12.0 {
                painter.clone().with_clip_rect(cell).text(
                    pos2(cell.right() - 6.0, cell.center().y),
                    Align2::RIGHT_CENTER,
                    text,
                    FontId::proportional(VALUE_FONT),
                    tint,
                );
            }
            x += col.width;
        }

        self.item_interaction(ui, &resp, index, item);
    }

    /// 表格行与图标单元格共用的点击语义：点选（Shift/Ctrl）、双击、右键菜单。
    fn item_interaction(&mut self, ui: &Ui, resp: &egui::Response, index: usize, item: RowItem) {
        let modifiers = ui.input(|input| input.modifiers);
        if resp.clicked() {
            self.on_row_click(index, modifiers.shift, modifiers.ctrl || modifiers.command);
        }
        if resp.double_clicked() {
            self.activate(item);
        }
        if let (true, Some(pointer)) = (resp.secondary_clicked(), resp.interact_pointer_pos()) {
            if item.as_sel().is_some_and(|sel| !self.sel.contains(&sel)) {
                self.select_only(item);
            }
            self.menu = Some((pointer, item));
        }
    }

    fn row_label(&self, item: RowItem, files: &[Entry]) -> (FileKind, String, Color32) {
        match item {
            RowItem::Parent => (FileKind::Folder, String::from(".."), MUTED),
            RowItem::Dir(node) => {
                let name = self
                    .nodes
                    .get(node)
                    .map(|item| item.name.clone())
                    .unwrap_or_default();
                (FileKind::Folder, name, NAVY)
            }
            RowItem::File { node, idx } => {
                let entry = &files[idx];
                // 表格里只显示末级文件名，完整路径只在全局搜索结果里补前缀。
                let leaf = split_path(&entry.name)
                    .last()
                    .map(|part| (*part).to_owned())
                    .unwrap_or_else(|| entry.name.clone());
                let kind = file_kind(&leaf);
                let label = if self.global && !self.search.trim().is_empty() {
                    let path = self.node_path(node);
                    if path.is_empty() {
                        leaf
                    } else {
                        format!("{path}/{leaf}")
                    }
                } else {
                    leaf
                };
                (kind, label, BODY)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, size: u64, is_dir: bool) -> Entry {
        Entry {
            name: name.to_owned(),
            size,
            compressed_size: size / 2,
            method: if is_dir {
                String::new()
            } else {
                "Deflate".to_owned()
            },
            is_dir,
        }
    }

    fn setup(items: &[(&str, u64, bool)]) -> (Browser, Vec<Entry>) {
        let files: Vec<Entry> = items
            .iter()
            .map(|(name, size, is_dir)| entry(name, *size, *is_dir))
            .collect();
        let mut browser = Browser::default();
        browser.rebuild("demo.zip", &files);
        browser.rows = browser.build_rows(&files);
        browser.rows_dirty = false;
        (browser, files)
    }

    fn names(browser: &Browser, files: &[Entry]) -> Vec<String> {
        // 直接复用表格的真实展示逻辑：非全局搜索只显示末级名，
        // 全局搜索补上前缀路径，目录显示节点名，父行显示 ".."。
        browser
            .build_rows(files)
            .into_iter()
            .map(|row| browser.row_label(row, files).1)
            .collect()
    }

    fn refresh(browser: &mut Browser, files: &[Entry]) {
        browser.rows = browser.build_rows(files);
        browser.rows_dirty = false;
    }

    #[test]
    fn root_shows_only_direct_children() {
        let (mut browser, files) = setup(&[
            ("docs/", 0, true),
            ("docs/a.txt", 10, false),
            ("docs/sub/b.txt", 20, false),
            ("readme.md", 5, false),
        ]);
        assert_eq!(browser.current_dir(), "");
        assert_eq!(browser.counts(), (1, 1));
        assert_eq!(
            names(&browser, &files),
            vec!["docs".to_owned(), "readme.md".to_owned()]
        );
        let docs = browser.nodes[0].dirs[0];
        browser.goto(docs);
        refresh(&mut browser, &files);
        assert_eq!(browser.current_dir(), "docs");
        assert_eq!(browser.counts(), (1, 1));
        assert_eq!(
            names(&browser, &files),
            vec!["..".to_owned(), "sub".to_owned(), "a.txt".to_owned()]
        );
        assert_eq!(browser.nodes[docs].size, 30);
        let sub = browser.nodes[docs].dirs[0];
        browser.goto(sub);
        assert_eq!(browser.current_dir(), "docs/sub");
        assert_eq!(browser.counts(), (1, 0));
    }

    #[test]
    fn regular_files_stay_files_with_leaf_names() {
        let (mut browser, files) = setup(&[
            ("README.md", 12, false),
            ("logo.png", 34, false),
            ("docs/", 0, true),
            ("docs/guide.md", 5, false),
        ]);
        // 根层只有真实目录 docs；README.md / logo.png 必须是文件，绝不能生成同名文件夹。
        assert_eq!(browser.counts(), (2, 1));
        assert_eq!(browser.nodes[0].files, vec![0, 1]);
        let root_dirs: Vec<String> = browser.nodes[0]
            .dirs
            .iter()
            .map(|&node| browser.nodes[node].name.clone())
            .collect();
        assert_eq!(root_dirs, vec!["docs".to_owned()]);
        assert!(!root_dirs.iter().any(|name| name == "README.md"));
        assert!(!root_dirs.iter().any(|name| name == "logo.png"));

        // 右侧显示纯末级文件名，类型判定与原始索引都不偏移。
        let (readme_kind, readme_label, _) =
            browser.row_label(RowItem::File { node: 0, idx: 0 }, &files);
        assert_eq!(readme_kind, FileKind::Doc);
        assert_eq!(readme_label, "README.md");
        let (png_kind, png_label, _) = browser.row_label(RowItem::File { node: 0, idx: 1 }, &files);
        assert_eq!(png_kind, FileKind::Image);
        assert_eq!(png_label, "logo.png");
        assert_ne!(readme_kind, FileKind::Folder);
        assert_ne!(png_kind, FileKind::Folder);

        browser.activate(RowItem::File { node: 0, idx: 0 });
        // 打开回传原始索引 0；可见顺序按名称排序：logo.png(1) 在 README.md(0) 之前。
        assert_eq!(browser.take_open().expect("应当请求打开"), (0, vec![1, 0]));

        // 进入 docs：下面只应有一个 guide.md 文件行，显示纯文件名。
        let docs = browser.nodes[0].dirs[0];
        browser.goto(docs);
        refresh(&mut browser, &files);
        assert_eq!(browser.counts(), (1, 0));
        assert_eq!(browser.rows.len(), 2);
        assert_eq!(browser.rows[0], RowItem::Parent);
        match browser.rows[1] {
            RowItem::File { node, idx } => {
                assert_eq!(node, docs);
                assert_eq!(idx, 3);
                assert_eq!(
                    browser.row_label(RowItem::File { node, idx }, &files).1,
                    "guide.md"
                );
            }
            other => panic!("docs 下应当是文件行，实际 {other:?}"),
        }
    }

    #[test]
    fn implicit_directories_and_mixed_separators() {
        let (browser, _files) = setup(&[
            ("x\\y\\z.txt", 3, false),
            ("x/y/q.txt", 4, false),
            ("/abs//k.txt", 5, false),
        ]);
        let x = browser.nodes[0]
            .dirs
            .iter()
            .copied()
            .find(|&node| browser.nodes[node].name == "x")
            .expect("应当有隐式目录 x");
        assert_eq!(browser.nodes[x].dir_entry, None);
        assert_eq!(browser.nodes[x].dirs.len(), 1);
        let y = browser.nodes[x].dirs[0];
        assert_eq!(browser.nodes[y].name, "y");
        assert_eq!(browser.nodes[y].files.len(), 2);
        assert_eq!(browser.nodes[y].size, 7);
        assert_eq!(browser.node_path(y), "x/y");
        let abs = browser.nodes[0]
            .dirs
            .iter()
            .copied()
            .find(|&node| browser.nodes[node].name == "abs")
            .expect("绝对路径不应越界");
        assert_eq!(browser.node_path(abs), "abs");
    }

    #[test]
    fn selecting_directory_includes_self_and_descendants() {
        let (mut browser, _files) = setup(&[
            ("a/", 0, true),
            ("a/b/", 0, true),
            ("a/b/c.txt", 1, false),
            ("a/d.txt", 2, false),
            ("e.txt", 3, false),
        ]);
        let a = browser.nodes[0].dirs[0];
        browser.select_only(RowItem::Dir(a));
        assert!(browser.has_selection());
        assert_eq!(browser.selection(), vec![0, 1, 2, 3]);
        assert!(!browser.selection().contains(&4));
    }

    #[test]
    fn implicit_descendants_are_selected_too() {
        let (mut browser, _files) = setup(&[("a/b/c.txt", 1, false), ("a/d/e.txt", 2, false)]);
        let a = browser.nodes[0].dirs[0];
        browser.select_only(RowItem::Dir(a));
        assert_eq!(browser.selection(), vec![0, 1]);
    }

    #[test]
    fn select_all_and_invert_cover_current_layer() {
        let (mut browser, files) =
            setup(&[("a/", 0, true), ("b.txt", 1, false), ("c.txt", 2, false)]);
        browser.select_all();
        assert_eq!(browser.sel.len(), 3);
        assert_eq!(browser.selection(), vec![0, 1, 2]);
        browser.invert_selection();
        assert!(!browser.has_selection());
        let a = browser.nodes[0].dirs[0];
        browser.select_only(RowItem::Dir(a));
        browser.invert_selection();
        assert_eq!(browser.sel.len(), 2);
        browser.select_all();
        refresh(&mut browser, &files);
        assert_eq!(browser.sel.len(), 3);
    }

    #[test]
    fn sorting_puts_folders_first_and_flips_direction() {
        let (mut browser, files) = setup(&[
            ("a/", 0, true),
            ("big.bin", 100, false),
            ("small.bin", 5, false),
        ]);
        assert_eq!(
            names(&browser, &files),
            vec!["a".to_owned(), "big.bin".to_owned(), "small.bin".to_owned()]
        );
        let folder = browser.nodes[0].dirs[0];
        browser.select_only(RowItem::Dir(folder));
        browser.set_sort(SortKey::Size);
        assert!(!browser.has_selection(), "排序应清空错位选择");
        assert_eq!(
            names(&browser, &files),
            vec!["a".to_owned(), "small.bin".to_owned(), "big.bin".to_owned()]
        );
        browser.set_sort(SortKey::Size);
        assert!(!browser.asc);
        assert_eq!(
            names(&browser, &files),
            vec!["a".to_owned(), "big.bin".to_owned(), "small.bin".to_owned()]
        );
    }

    #[test]
    fn local_search_stays_in_layer_and_global_search_crosses_layers() {
        let (mut browser, files) = setup(&[
            ("docs/report.txt", 10, false),
            ("docs/other.bin", 5, false),
            ("report.txt", 3, false),
            ("src/app.rs", 7, false),
        ]);
        browser.search = "report".to_owned();
        browser.on_query_changed();
        assert_eq!(names(&browser, &files), vec!["report.txt".to_owned()]);

        browser.toggle_global_search();
        browser.search = "report".to_owned();
        browser.on_query_changed();
        let found = names(&browser, &files);
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|name| name == "docs/report.txt"));
        assert!(found.iter().any(|name| name == "report.txt"));

        browser.search.clear();
        browser.on_query_changed();
        assert_eq!(browser.counts(), (1, 2));
        // 目录始终排在文件之前：docs、src 是目录，report.txt 是文件。
        assert_eq!(
            names(&browser, &files),
            vec!["docs".to_owned(), "src".to_owned(), "report.txt".to_owned()]
        );
    }

    #[test]
    fn activating_file_returns_index_and_sorted_snapshot() {
        let (mut browser, files) = setup(&[
            ("b.txt", 5, false),
            ("a.txt", 9, false),
            ("c.txt", 1, false),
        ]);
        browser.set_sort(SortKey::Size);
        refresh(&mut browser, &files);
        let first = browser.rows[0];
        browser.activate(first);
        let (index, view) = browser.take_open().expect("应当请求打开");
        assert_eq!(files[index].name, "c.txt");
        assert_eq!(view, vec![2, 0, 1]);
        assert_eq!(browser.take_open(), None);
        assert_eq!(browser.take_action(), None);
    }

    #[test]
    fn entering_and_leaving_directories() {
        let (mut browser, _files) = setup(&[("a/b/c.txt", 1, false)]);
        let a = browser.nodes[0].dirs[0];
        browser.activate(RowItem::Dir(a));
        assert_eq!(browser.current_dir(), "a");
        let inner = browser.nodes[a].dirs[0];
        browser.activate(RowItem::Dir(inner));
        assert_eq!(browser.current_dir(), "a/b");
        assert!(browser.expanded.contains(&a));
        assert!(browser.expanded.contains(&inner));
        browser.up();
        assert_eq!(browser.current_dir(), "a");
        browser.up();
        assert_eq!(browser.current_dir(), "");
        browser.up();
        assert_eq!(browser.current_dir(), "");
    }

    #[test]
    fn same_names_in_different_layers_stay_distinct() {
        let (mut browser, files) = setup(&[
            ("x/log.txt", 1, false),
            ("y/log.txt", 2, false),
            ("log.txt", 3, false),
        ]);
        assert_eq!(browser.counts(), (1, 2));
        let x = browser.nodes[0].dirs[0];
        let y = browser.nodes[0].dirs[1];
        assert_eq!(browser.nodes[x].name, "x");
        assert_eq!(browser.nodes[y].name, "y");
        browser.select_only(RowItem::Dir(x));
        assert_eq!(browser.selection(), vec![0]);
        browser.select_only(RowItem::Dir(y));
        assert_eq!(browser.selection(), vec![1]);
        refresh(&mut browser, &files);
        assert_eq!(browser.counts(), (1, 2));
    }

    #[test]
    fn hostile_and_deep_paths_are_bounded_and_iterative() {
        let deep = format!(
            "{}/leaf.txt",
            (0..2000)
                .map(|index| format!("d{index}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        let (browser, _files) = setup(&[
            ("../../etc/passwd", 1, false),
            ("/abs//x.txt", 2, false),
            (deep.as_str(), 3, false),
        ]);
        let root_names: Vec<&str> = browser.nodes[0]
            .dirs
            .iter()
            .map(|&node| browser.nodes[node].name.as_str())
            .collect();
        assert!(root_names.contains(&"etc"));
        assert!(root_names.contains(&"abs"));
        assert!(root_names.contains(&"d0"));
        assert!(browser.nodes.len() <= MAX_DEPTH + 8);

        let mut probe = browser;
        probe.expanded = (0..probe.nodes.len()).collect();
        let rows = probe.build_tree_rows();
        assert_eq!(rows.len(), probe.nodes.len());
        assert!(rows.iter().all(|row| row.depth <= MAX_DEPTH));
    }

    #[test]
    fn empty_directories_survive_and_merge() {
        let (browser, _files) = setup(&[
            ("empty/", 0, true),
            ("dir/", 0, true),
            ("dir/f.txt", 1, false),
            ("root.txt", 2, false),
        ]);
        assert_eq!(browser.counts(), (1, 2));
        let find = |name: &str| {
            browser.nodes[0]
                .dirs
                .iter()
                .copied()
                .find(|&node| browser.nodes[node].name == name)
                .expect("目录应当存在")
        };
        let empty = find("empty");
        assert!(browser.nodes[empty].files.is_empty());
        assert_eq!(browser.nodes[empty].dir_entry, Some(0));
        let dir = find("dir");
        assert_eq!(browser.nodes[dir].dir_entry, Some(1));
        assert_eq!(browser.nodes[dir].files, vec![2]);
    }

    #[test]
    fn toggles_and_quick_flags() {
        let (mut browser, _files) = setup(&[("a.txt", 1, false)]);
        assert_eq!(browser.view, ViewMode::Details);
        assert!(browser.tree_visible);
        assert!(browser.exact_bytes);
        assert!(!browser.global);
        browser.toggle_details();
        browser.toggle_tree();
        browser.toggle_sizes();
        browser.toggle_global_search();
        assert_eq!(browser.view, ViewMode::Icons);
        assert!(!browser.tree_visible);
        assert!(!browser.exact_bytes);
        assert!(browser.global);
        browser.focus_search();
        assert!(browser.focus_search);
        assert!(!browser.has_selection());
    }

    #[test]
    fn view_switch_keeps_details_by_default_and_shares_rows() {
        let (mut browser, files) = setup(&[("a.txt", 1, false), ("b.txt", 2, false)]);
        assert_eq!(browser.view, ViewMode::Details);
        // 默认详细列表：宽窗口显示名称 + 压缩后大小 + 原始大小 + 类型 + 压缩方式。
        assert_eq!(
            browser
                .columns(900.0)
                .iter()
                .map(|col| col.key)
                .collect::<Vec<_>>(),
            vec![
                SortKey::Name,
                SortKey::Compressed,
                SortKey::Size,
                SortKey::Type,
                SortKey::Method
            ]
        );
        browser.toggle_details();
        assert_eq!(browser.view, ViewMode::Icons);
        // 图标视图只用名称列（其余列不参与绘制），但可见行缓存不变。
        assert_eq!(browser.columns(900.0).len(), 1);
        assert_eq!(browser.rows.len(), 2);
        browser.toggle_details();
        assert_eq!(browser.view, ViewMode::Details);
        // 再切回详细列表，排序/筛选结果仍是同一份。
        assert_eq!(names(&browser, &files), vec!["a.txt", "b.txt"]);
    }

    #[test]
    fn detail_columns_can_be_hidden_but_name_stays() {
        let (mut browser, _files) = setup(&[("a.txt", 1, false)]);
        let keys = |browser: &Browser, width: f32| {
            browser
                .columns(width)
                .into_iter()
                .map(|col| col.key)
                .collect::<Vec<_>>()
        };
        for key in [
            SortKey::Compressed,
            SortKey::Size,
            SortKey::Type,
            SortKey::Method,
        ] {
            assert!(browser.column_visible(key), "{key:?} 默认应当可见");
            browser.toggle_column(key);
            assert!(!browser.column_visible(key), "{key:?} 应当可以隐藏");
            assert!(!keys(&browser, 900.0).contains(&key));
            browser.toggle_column(key);
            assert!(keys(&browser, 900.0).contains(&key));
        }
        // 名称列永远是第一列且不可隐藏。
        browser.toggle_column(SortKey::Name);
        assert!(browser.column_visible(SortKey::Name));
        assert_eq!(keys(&browser, 900.0).first(), Some(&SortKey::Name));
        // 窄窗口即便勾选，也会自动收起类型/压缩方式，避免名称列被挤没。
        assert!(!keys(&browser, 640.0).contains(&SortKey::Method));
        assert!(!keys(&browser, 640.0).contains(&SortKey::Type));
        assert!(keys(&browser, 640.0).contains(&SortKey::Name));
    }

    #[test]
    fn hiding_the_sorted_column_falls_back_to_name_order() {
        let (mut browser, files) = setup(&[("b.txt", 2, false), ("a.txt", 1, false)]);
        browser.set_sort(SortKey::Size);
        refresh(&mut browser, &files);
        assert_eq!(browser.sort, SortKey::Size);
        browser.set_column_visible(SortKey::Size, false);
        assert!(!browser.column_visible(SortKey::Size));
        assert_eq!(browser.sort, SortKey::Name);
        assert!(browser.asc);
        assert!(!browser.has_selection());
        assert_eq!(names(&browser, &files), vec!["a.txt", "b.txt"]);
    }

    #[test]
    fn icon_grid_math_maps_visible_tiles_only() {
        let files: Vec<Entry> = (0..1000)
            .map(|index| entry(&format!("f{index:04}.txt"), 1, false))
            .collect();
        let mut browser = Browser::default();
        browser.rebuild("big.zip", &files);
        browser.rows = browser.build_rows(&files);
        assert_eq!(browser.rows.len(), 1000);

        // 宽度正好放 4 列：每行 4 个，共 250 行；行高固定，便于虚拟化。
        let width = TILE_W * 4.0 + GRID_PAD;
        assert_eq!(browser.grid_columns(width), 4);
        assert_eq!(browser.grid_rows(width), 250);
        let (index, item) = browser.tile_at(3, 2, 4).expect("第 4 行第 3 列应当存在");
        assert_eq!(index, 14);
        assert_eq!(item, browser.rows[14]);
        // 越界坐标不 panic，也不去遍历全部行。
        assert!(browser.tile_at(250, 0, 4).is_none());
        assert!(browser.tile_at(0, 4, 4).is_none());
        assert!(browser.tile_at(0, 0, 0).is_none());
        // 极窄窗口至少 1 列，绝不出现除零。
        assert_eq!(browser.grid_columns(1.0), 1);
        assert_eq!(browser.grid_rows(1.0), 1000);
    }

    #[test]
    fn icon_view_keeps_selection_menu_and_activation_semantics() {
        let (mut browser, _files) = setup(&[
            ("dir/", 0, true),
            ("dir/x.txt", 1, false),
            ("a.txt", 2, false),
            ("b.txt", 3, false),
        ]);
        browser.set_view(ViewMode::Icons);
        // 根层行：目录 dir、a.txt、b.txt（与详细列表完全一致）。
        assert_eq!(browser.rows.len(), 3);
        let dir = browser.nodes[0].dirs[0];
        assert_eq!(browser.rows[0], RowItem::Dir(dir));

        browser.on_row_click(0, false, false);
        assert_eq!(browser.selection(), vec![0, 1]);
        // 图标视图按整行步进：下移一格到 a.txt。
        browser.step_cursor(1);
        assert_eq!(browser.selection(), vec![2]);
        browser.step_cursor(-1);
        assert_eq!(browser.selection(), vec![0, 1]);

        browser.activate(browser.rows[2]);
        assert_eq!(
            browser.take_open().expect("双击应当请求打开"),
            (3, vec![2, 3])
        );

        // 右键菜单与表格共用同一入口：记录的是同一份可见行里的条目。
        browser.select_only(browser.rows[1]);
        browser.menu = Some((pos2(1.0, 2.0), browser.rows[1]));
        assert_eq!(
            browser.menu.map(|(_, item)| item),
            Some(RowItem::File { node: 0, idx: 2 })
        );
        assert!(browser.sel.contains(&Sel::File(2)));
    }

    #[test]
    fn both_views_render_without_panicking() {
        let files = [
            entry("dir/", 0, true),
            entry("dir/b.png", 2, false),
            entry("a.txt", 1, false),
        ];
        let ctx = egui::Context::default();
        let mut browser = Browser::default();
        for view in [ViewMode::Details, ViewMode::Icons] {
            browser.set_view(view);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900.0, 600.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    browser.show(ui, Path::new("demo.zip"), &files);
                });
            });
            assert_eq!(browser.view, view);
            assert_eq!(browser.rows.len(), 2);
            assert_eq!(browser.current_dir(), "");
        }
    }

    #[test]
    fn truncated_models_are_reported_explicitly() {
        let deep = format!(
            "{}/leaf.txt",
            (0..MAX_DEPTH + 8)
                .map(|index| format!("d{index}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        let (mut browser, _files) = setup(&[(deep.as_str(), 1, false), ("ok.txt", 2, false)]);
        assert_eq!(browser.depth_truncated, 1);
        let notice = browser.truncation_notice().expect("层级截断必须提示");
        assert!(notice.contains(&MAX_DEPTH.to_string()), "{notice}");
        assert!(notice.contains("静默遗漏"), "{notice}");

        // 节点上限与左树护栏同样不能静默：直接构造状态验证提示文案。
        browser.depth_truncated = 0;
        browser.nodes_truncated = 7;
        assert!(browser.truncation_notice().unwrap().contains('7'));
        browser.nodes_truncated = 0;
        assert_eq!(browser.truncation_notice(), None);
        browser.tree_overflow.set(true);
        assert!(browser.truncation_notice().unwrap().contains("目录树"));
        browser.tree_overflow.set(false);
        assert_eq!(browser.truncation_notice(), None);
    }

    #[test]
    fn rebuild_clears_previous_truncation_flags() {
        let deep = format!(
            "{}/leaf.txt",
            (0..MAX_DEPTH + 4)
                .map(|index| format!("d{index}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        let mut browser = Browser::default();
        let deep_files = [entry(&deep, 1, false)];
        browser.rebuild("deep.zip", &deep_files);
        assert_eq!(browser.depth_truncated, 1);
        let plain = [entry("a.txt", 1, false)];
        browser.rebuild("plain.zip", &plain);
        assert_eq!(browser.depth_truncated, 0);
        assert_eq!(browser.nodes_truncated, 0);
        assert!(!browser.tree_overflow.get());
        assert_eq!(browser.truncation_notice(), None);
    }

    #[test]
    fn size_and_type_formatting() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(kind_label("a.tar.gz", false), "GZ 文件");
        assert_eq!(kind_label("noext", false), "文件");
        assert_eq!(kind_label("x", true), "文件夹");
        assert_eq!(file_kind("a.zip"), FileKind::Archive);
        assert_eq!(file_kind("b.png"), FileKind::Image);
    }

    #[test]
    fn pre_show_calls_are_safe() {
        let mut browser = Browser::default();
        assert_eq!(browser.current_dir(), "");
        assert_eq!(browser.counts(), (0, 0));
        assert!(!browser.has_selection());
        assert!(browser.selection().is_empty());
        assert_eq!(browser.take_open(), None);
        assert_eq!(browser.take_action(), None);
        browser.up();
        browser.select_all();
        browser.invert_selection();
        assert!(!browser.has_selection());
        browser.toggle_tree();
        browser.toggle_details();
        browser.toggle_sizes();
        browser.toggle_global_search();
        browser.focus_search();
        assert!(browser.focus_search);
    }
}
