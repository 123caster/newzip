//! 设置中心九个分类的表单绘制层。
//!
//! 本模块只做两件事：**画出控件**、**把用户改动写进草稿**。
//!
//! * 草稿是 [`Options`]（由 `settings.rs` 持有）。本模块不写盘、不删文件；
//!   保存、导出与导入一律由 `settings` 调用 `Options` 自己的方法，路径类设置
//!   （`temp_dir`、`editor`、`output_dir`）因此不会随导出泄漏，导入时也会被忽略。
//! * 需要主窗口执行的动作（打开 Windows 默认应用、清空最近记录、清理缓存、导入、导出、
//!   恢复默认）一律只以动作名返回，**确认与执行全部交给 `settings` 统一处理**：
//!   本模块不再弹确认行，也不直接删文件、写文件或重置草稿，因此同一个动作不会被
//!   确认两次。文件关联的注册 / 注销是例外——它们的确认留在本模块，确认一次触发一次。
//! * 搜索规则：查询同时匹配控件标题与常用别名；命中时该页只显示命中的条目，并把焦点
//!   交给第一个命中的控件（`Response::request_focus`）。焦点交接按「查询 + 分类」
//!   记账，同一组合只交一次；用户仍在输入时不抢焦点。
//! * 文件关联的注册 / 注销确认留在本模块，但「应用」「确定」「取消」、关闭窗口与
//!   切换分类都会调用 `clear_pending`（或就近丢弃），保证不会有待确认的注册操作
//!   残留到下一次打开。
//! * 缓存占用走 `cached_usage`：只在临时目录 / 缓存上限变化或超过 `USAGE_TTL` 时
//!   重新统计，避免设置窗口每帧扫目录。
//! * 查看偏好沿用 `browser` 的 `view_bits` 位布局（树形列表、精确字节、大图标、四个
//!   内置列、五个附加列），本模块只读写传进来的那 12 位，不另存一份。
//! * 视觉：每项一行（行高 36 点），标签左对齐到固定列宽，控件统一从标签列右侧起画，
//!   布尔项一律画成右侧的滑动开关，行间只留一条浅分隔线；说明性文字尽量塞进悬浮提示，
//!   行上只保留错误、安全与「为什么不适用」的原因。
//!   例外是容易误读的取值（如并发数量 0）：在行下常驻一句简短说明，窄窗口换行而不截断。

use std::cell::RefCell;
use std::ops::RangeInclusive;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, ComboBox, CornerRadius, DragValue, Response, RichText, Stroke, StrokeKind, Ui,
};

use crate::options::Options;
use crate::theme::Palette;

/// 九个分类的显示名，顺序与《设置中心规划》第 2 节一致。
pub(super) const PAGES: [&str; 9] = [
    "常规设置",
    "外观与界面",
    "压缩设置",
    "解压设置",
    "性能设置",
    "文件关联",
    "安全与隐私",
    "查看与编辑",
    "高级设置",
];

// ---------------------------------------------------------------------------
// 位布局与取值范围
// ---------------------------------------------------------------------------

/// 树形列表。
const BIT_TREE: u32 = 0;
/// 精确字节显示。
const BIT_EXACT_BYTES: u32 = 1;
/// 大图标视图。
const BIT_ICONS: u32 = 2;
/// 「压缩后大小」列。
const BIT_COL_COMPRESSED: u32 = 3;
/// 「原始大小」列。
const BIT_COL_SIZE: u32 = 4;
/// 「类型」列。
const BIT_COL_KIND: u32 = 5;
/// 「压缩方式」列。
const BIT_COL_METHOD: u32 = 6;
/// 附加列掩码的最低位（修改时间 / 加密算法 / CRC32 / 属性 / 备注）。
const BIT_EXTRA: u32 = 7;
/// 视图位的默认值：树形列表与四个内置列默认开启，大图标、精确字节与附加列默认关闭。
///
/// 121 = 0b1111001（树形列表 + 压缩后大小 / 原始大小 / 类型 / 压缩方式），
/// 视图位只是「易读」的位组合，不追求与任何外部精确值一致。
/// 表单里已不再有「恢复默认」按钮（统一交给 `settings`），因此这个常量只由
/// 测试读取，生产构建里允许暂时闲置。
#[allow(dead_code)]
const DEFAULT_VIEW_BITS: u16 = 121;

/// 并发上限（0 表示采用默认值）。
const MAX_THREADS: u32 = 32;
/// 并发路数为 0 时实际采用的默认路数。
const DEFAULT_THREADS: u32 = 4;
/// 「自动」调度策略下的并发上限。
const AUTO_MAX_THREADS: u32 = 8;
/// 以 MiB 计的容量上限。
const MAX_MIB: u32 = 1_048_576;

/// 默认压缩格式。
const FORMAT_OPTIONS: &[(&str, u32)] = &[
    ("ZIP", 0),
    ("7Z", 1),
    ("TAR", 2),
    ("GZIP", 3),
    ("BZIP2", 4),
    ("XZ", 5),
];
/// 普通 ZIP 的调度策略。
const SCHEDULE_OPTIONS: &[(&str, u32)] = &[("自动", 0), ("按数量均衡", 1), ("按大小均衡", 2)];
/// 同名目录的处理方式。
const FOLDER_CONFLICT_OPTIONS: &[(&str, u32)] = &[("自动编号", 0), ("跳过", 1), ("报错停止", 2)];
/// 同名文件的处理方式。
const FILE_CONFLICT_OPTIONS: &[(&str, u32)] = &[("每次询问", 0), ("跳过", 1), ("自动编号", 2)];
/// 文本查看器的内容编码。
const TEXT_ENCODING_OPTIONS: &[(&str, u32)] = &[("自动识别", 0), ("UTF-8", 1), ("GBK", 2)];
/// 浏览方式（写入视图位 2）。
const VIEW_MODE_OPTIONS: &[(&str, u32)] = &[("详细列表", 0), ("大图标", 1)];

/// 普通 ZIP 解压时每一路的估算内存占用（MiB）。
///
/// 只是估算并发预算用的参考值，不是硬上限：引擎在内存吃紧时降低并发，
/// 而不是中断任务。
const PER_TASK_MIB: u32 = 32;

// ---------------------------------------------------------------------------
// 各格式的可选项：档位、算法与不适用的原因
// ---------------------------------------------------------------------------

/// 某格式可选的压缩档位区间。
///
/// 取值与 `extras::Level::from_code` 的分档一致：0–3 快速（`-mx=1`）、
/// 4–6 标准（`-mx=5`）、7 及以上最大（`-mx=9`）。TAR 只打包、不压缩，
/// 因此没有任何档位。
fn level_range(format: u32) -> Option<RangeInclusive<u32>> {
    match format {
        0 | 1 | 3..=5 => Some(0..=9),
        // TAR（2）只打包不压缩，没有档位；未知格式同样没有。
        _ => None,
    }
}

/// 档位对应的算法说明。表单里只作悬停提示，因此写得短。
fn level_note(format: u32) -> &'static str {
    match format {
        0 => "ZIP · deflate：0–3 快速、4–6 标准、7–9 最大",
        1 => "7Z · LZMA2：0–3 快速、4–6 标准、7–9 最大",
        2 => "TAR 只打包不压缩",
        3 => "GZIP · deflate：0–3 快速、4–6 标准、7–9 最大",
        4 => "BZIP2 · bzip2：0–3 快速、4–6 标准、7–9 最大",
        5 => "XZ · LZMA2：0–3 快速、4–6 标准、7–9 最大",
        _ => "未知格式，没有可用的压缩档位",
    }
}

/// 把档位收窄到该格式实际支持的区间；没有档位的格式原样返回。
fn clamp_level(format: u32, level: u32) -> u32 {
    match level_range(format) {
        Some(range) => level.clamp(*range.start(), *range.end()),
        None => level,
    }
}

/// 格式的显示名（未知值为「未知格式」）。
///
/// 表单不再在行下陈列「当前格式 X 已禁用某项」的长句，禁用原因改由悬停提示给出；
/// 这个映射仍保留给测试与后续文案使用。
#[allow(dead_code)]
fn format_name(format: u32) -> &'static str {
    FORMAT_OPTIONS
        .iter()
        .find(|(_, code)| *code == format)
        .map(|(label, _)| *label)
        .unwrap_or("未知格式")
}

/// 某格式是否支持 7Z 固实压缩。
fn supports_solid(format: u32) -> bool {
    // 固实压缩只有 7Z 容器有；ZIP 的「固实」概念不成立。
    format == 1
}

/// 某格式是否支持传统分卷（ZIP 的 .z01 / .z02 方式）。
fn supports_classic_split(format: u32) -> bool {
    // 传统分卷是 ZIP 的专有方式；7Z 只有等大小分卷，其余格式不分卷。
    format == 0
}

/// 某格式是否支持分卷。
fn supports_split(format: u32) -> bool {
    format <= 1
}

/// 某格式是否支持压缩后校验。
fn supports_verify(format: u32) -> bool {
    // 所有支持的写出器都能在读回时校验数据；TAR 也能核对长度与 CRC。
    matches!(format, 0..=5)
}

// ---------------------------------------------------------------------------
// 条目表：控件标题 + 搜索别名
// ---------------------------------------------------------------------------

/// 一个设置项。`label` 同时是控件标题，`keywords` 是常用别名。
struct Item {
    label: &'static str,
    keywords: &'static [&'static str],
}

const fn item(label: &'static str, keywords: &'static [&'static str]) -> Item {
    Item { label, keywords }
}

// 常规设置
const I_REMEMBER_SIZE: Item = item("记住窗口大小", &["窗口", "大小", "尺寸", "window"]);
const I_MINIMIZE_ON_CLOSE: Item = item("关闭窗口时最小化到托盘", &["托盘", "最小化", "关闭"]);
const I_NOTIFY: Item = item("任务完成通知", &["通知", "提醒", "notify"]);
const I_AUTO_CLOSE: Item = item("任务完成后关闭进度窗口", &["进度", "自动关闭", "完成"]);

// 外观与界面
const I_DARK: Item = item("深色主题", &["主题", "深色", "暗色", "dark"]);
const I_FONT_SIZE: Item = item("界面字体大小", &["字体", "字号", "font"]);
const I_ROW_HEIGHT: Item = item("列表行高", &["行高", "高度", "row"]);
const I_SHOW_SIDEBAR: Item = item("显示侧边栏", &["侧边栏", "边栏", "sidebar"]);
const I_SHOW_STATUS: Item = item("显示状态栏", &["状态栏", "status"]);
const I_EXACT_BYTES: Item = item("以精确字节显示大小", &["精确字节", "字节", "大小", "exact"]);

// 压缩设置
const I_FORMAT: Item = item("默认压缩格式", &["格式", "默认格式", "zip", "7z"]);
const I_LEVEL: Item = item("压缩等级", &["等级", "压缩率", "level"]);
const I_SOLID: Item = item("7Z 固实压缩", &["固实", "solid"]);
const I_CLASSIC_SPLIT: Item = item("ZIP 使用传统分卷方式", &["分卷", "传统", "split"]);
const I_SPLIT_MIB: Item = item("默认分卷大小（MiB）", &["分卷大小", "卷大小", "体积"]);
const I_VERIFY: Item = item("压缩后校验", &["校验", "验证", "verify"]);
const I_PRESETS: Item = item(
    "自定义压缩预设",
    &["预设", "方案", "preset", "右键菜单", "菜单"],
);

// 解压设置
const I_OUTPUT_DIR: Item = item("默认解压位置", &["解压位置", "输出", "目标", "output"]);
const I_SMART: Item = item("启用智能解压", &["智能", "smart"]);
const I_FOLDER_CONFLICT: Item = item("同名目录处理", &["同名目录", "冲突", "编号"]);
const I_FILE_CONFLICT: Item = item("同名文件处理", &["同名文件", "覆盖", "询问"]);
const I_OPEN_FOLDER: Item = item("解压完成后打开目标文件夹", &["打开文件夹", "打开目录"]);
const I_PRESERVE_TIME: Item = item("保留文件修改时间", &["修改时间", "时间戳", "mtime"]);
const I_CODEPAGE: Item = item("文件名代码页", &["代码页", "编码", "codepage"]);

// 性能设置
const I_SCHEDULE: Item = item("ZIP 并行调度策略", &["调度", "并行", "zip"]);
const I_THREADS: Item = item("解压并发数量", &["并发", "线程", "threads"]);
const I_MEMORY: Item = item("内存使用上限（MiB）", &["内存", "memory"]);
const I_CACHE_LIMIT: Item = item("缓存上限（MiB）", &["缓存上限", "cache"]);
const I_LOW_SPACE: Item = item("低空间提醒阈值（MiB）", &["空间", "磁盘", "低空间"]);
const I_TEMP_DIR: Item = item("临时目录", &["临时", "temp", "暂存"]);
const I_CACHE_USAGE: Item = item("缓存占用", &["占用", "缓存用量", "空间"]);
const I_CLEAN_CACHE: Item = item("立即清理缓存", &["清理缓存", "清理", "clean"]);

// 文件关联
const I_ASSOC_FORMATS: Item = item("可关联的压缩格式", &["关联", "格式", "扩展名"]);
const I_ASSOC_MENU: Item = item("注册右键菜单", &["右键", "菜单", "menu", "shell"]);
const I_ASSOC_ICON: Item = item("注册文件图标", &["图标", "icon", "defaulticon"]);
const I_REGISTER: Item = item("注册文件关联", &["注册", "关联", "install"]);
const I_UNREGISTER: Item = item("注销文件关联", &["注销", "取消注册", "uninstall"]);
const I_SYSTEM: Item = item(
    "打开 Windows 默认应用设置",
    &["默认应用", "默认程序", "windows"],
);

// 安全与隐私
const I_SCAN_FIRST: Item = item("打开前强制 AMSI 扫描", &["amsi", "扫描", "杀毒"]);
const I_SCAN_MIB: Item = item("AMSI 扫描上限（MiB）", &["扫描上限", "上限", "amsi"]);
const I_MARK_ZONE: Item = item("释放文件时标记来源", &["来源", "标记", "motw", "zone"]);
const I_CLEANUP: Item = item("临时明文清理", &["明文", "临时文件", "cleanup"]);
const I_KEEP_RECENT: Item = item("退出后保留最近记录", &["最近记录", "历史", "recent"]);
const I_CLEAR_HISTORY: Item = item("清空最近记录", &["清空", "最近", "clear"]);
const I_BACKUP_PROMPT: Item = item(
    "修改压缩包前显示备份位置",
    &["备份", "bak", "提示", "backup"],
);

// 查看与编辑
const I_VIEW_MODE: Item = item("默认浏览方式", &["浏览", "视图", "列表", "图标"]);
const I_TREE: Item = item("树形列表", &["树", "树形", "tree"]);
const I_COL_COMPRESSED: Item = item("显示压缩后大小列", &["列", "压缩后"]);
const I_COL_SIZE: Item = item("显示原始大小列", &["列", "原始大小"]);
const I_COL_KIND: Item = item("显示类型列", &["列", "类型"]);
const I_COL_METHOD: Item = item("显示压缩方式列", &["列", "压缩方式"]);
const I_EXTRA_TIME: Item = item("附加列：修改时间", &["附加列", "修改时间"]);
const I_EXTRA_CIPHER: Item = item("附加列：加密算法", &["附加列", "加密算法"]);
const I_EXTRA_CRC: Item = item("附加列：CRC32", &["附加列", "crc", "校验"]);
const I_EXTRA_ATTR: Item = item("附加列：属性", &["附加列", "属性"]);
const I_EXTRA_NOTE: Item = item("附加列：备注", &["附加列", "备注", "注释"]);
const I_VIEWER_FIT: Item = item("图片查看器适应窗口", &["图片", "查看器", "fit"]);
const I_TEXT_ENCODING: Item = item("文本内容编码", &["文本编码", "utf8", "gbk"]);
const I_EDITOR: Item = item("外部编辑器程序", &["编辑器", "editor", "外部程序"]);

// 高级设置
const I_EXPERIMENTAL: Item = item(
    "实验性功能：双击 EXE 进入游戏按需启动确认",
    &["实验", "experimental", "exe", "游戏", "按需启动"],
);
const I_DIAGNOSTICS: Item = item("诊断日志", &["日志", "诊断", "diagnostics"]);
const I_EXPORT: Item = item("导出配置文件", &["导出", "export", "备份"]);
const I_IMPORT: Item = item("导入配置文件", &["导入", "import", "恢复"]);
const I_RESET: Item = item("恢复默认设置", &["恢复默认", "重置", "reset", "默认"]);

const GENERAL: &[Item] = &[I_REMEMBER_SIZE, I_MINIMIZE_ON_CLOSE, I_NOTIFY, I_AUTO_CLOSE];
const APPEARANCE: &[Item] = &[
    I_DARK,
    I_FONT_SIZE,
    I_ROW_HEIGHT,
    I_SHOW_SIDEBAR,
    I_SHOW_STATUS,
    I_EXACT_BYTES,
];
const COMPRESSION: &[Item] = &[
    I_FORMAT,
    I_LEVEL,
    I_SOLID,
    I_CLASSIC_SPLIT,
    I_SPLIT_MIB,
    I_VERIFY,
    I_PRESETS,
];
const EXTRACTION: &[Item] = &[
    I_OUTPUT_DIR,
    I_SMART,
    I_FOLDER_CONFLICT,
    I_FILE_CONFLICT,
    I_OPEN_FOLDER,
    I_PRESERVE_TIME,
    I_CODEPAGE,
];
const PERFORMANCE: &[Item] = &[
    I_SCHEDULE,
    I_THREADS,
    I_MEMORY,
    I_CACHE_LIMIT,
    I_LOW_SPACE,
    I_TEMP_DIR,
    I_CACHE_USAGE,
    I_CLEAN_CACHE,
];
const ASSOCIATION: &[Item] = &[
    I_ASSOC_FORMATS,
    I_ASSOC_MENU,
    I_ASSOC_ICON,
    I_REGISTER,
    I_UNREGISTER,
    I_SYSTEM,
];
const SECURITY: &[Item] = &[
    I_SCAN_FIRST,
    I_SCAN_MIB,
    I_MARK_ZONE,
    I_CLEANUP,
    I_BACKUP_PROMPT,
    I_KEEP_RECENT,
    I_CLEAR_HISTORY,
];
const VIEWING: &[Item] = &[
    I_VIEW_MODE,
    I_TREE,
    I_COL_COMPRESSED,
    I_COL_SIZE,
    I_COL_KIND,
    I_COL_METHOD,
    I_EXTRA_TIME,
    I_EXTRA_CIPHER,
    I_EXTRA_CRC,
    I_EXTRA_ATTR,
    I_EXTRA_NOTE,
    I_VIEWER_FIT,
    I_TEXT_ENCODING,
    I_EDITOR,
];
const ADVANCED: &[Item] = &[I_EXPERIMENTAL, I_DIAGNOSTICS, I_EXPORT, I_IMPORT, I_RESET];

/// 取某个分类的全部条目；越界分类返回空表。
fn page_items(page: usize) -> &'static [Item] {
    match page {
        0 => GENERAL,
        1 => APPEARANCE,
        2 => COMPRESSION,
        3 => EXTRACTION,
        4 => PERFORMANCE,
        5 => ASSOCIATION,
        6 => SECURITY,
        7 => VIEWING,
        8 => ADVANCED,
        _ => &[],
    }
}

// ---------------------------------------------------------------------------
// 搜索
// ---------------------------------------------------------------------------

/// 标题或别名是否命中查询（调用方保证查询已转小写）。
fn hit(item: &Item, lowered: &str) -> bool {
    if item.label.to_lowercase().contains(lowered) {
        return true;
    }
    item.keywords
        .iter()
        .any(|key| key.to_lowercase().contains(lowered))
}

/// 某个分类是否与查询有关。空查询视为全部相关；供左侧导航过滤。
pub(super) fn matches(page: usize, query: &str) -> bool {
    let items = page_items(page);
    if items.is_empty() {
        return false;
    }
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let lowered = query.to_lowercase();
    items.iter().any(|item| hit(item, &lowered))
}

/// 焦点交接状态：跨帧保留，保证「同一个查询在同一页只交出一次焦点」。
///
/// 早先每帧都对命中的控件调用 `request_focus`，等于每帧把搜索框的焦点抢走，
/// 用户敲一个字就被打断。这里记下：上一次看到的查询与分类，以及**当前查询**下
/// 已经交接过焦点的分类集合。换查询时整表清空（重新武装），同一「查询 + 分类」
/// 不重复交接；因此来回切换分类也不会把搜索框的焦点反复抢走。
struct FocusState {
    /// 上一次看到的查询（小写、去空白）。
    seen_query: String,
    /// 已经交出过焦点的「查询 + 分类」组合。
    ///
    /// 只保留**当前查询**下的组合（换查询时整表清空），因此最多等于分类数量，
    /// 既不会因为来回切换分类而反复抢焦点，也不会无限增长。
    handed: Vec<(String, usize)>,
}

thread_local! {
    static FOCUS: RefCell<FocusState> = const {
        RefCell::new(FocusState {
            seen_query: String::new(),
            handed: Vec::new(),
        })
    };
}

/// 「查询 + 分类」这个组合是否已经交接过焦点。
fn already_handed(query: &str, page: usize) -> bool {
    FOCUS.with(|slot| {
        slot.borrow()
            .handed
            .iter()
            .any(|(handed_query, handed_page)| handed_query == query && *handed_page == page)
    })
}

/// 记下焦点已经交接给「该查询 + 该分类」的第一个命中控件。
fn mark_handed(query: &str, page: usize) {
    FOCUS.with(|slot| {
        let mut state = slot.borrow_mut();
        if state
            .handed
            .iter()
            .any(|(handed_query, handed_page)| handed_query == query && *handed_page == page)
        {
            return;
        }
        state.handed.push((query.to_owned(), page));
    });
}

/// 仅供测试：清空焦点交接状态。
#[cfg(test)]
fn reset_focus_state() {
    FOCUS.with(|slot| {
        let mut state = slot.borrow_mut();
        state.seen_query = String::new();
        state.handed.clear();
    });
}

/// 渲染期的过滤与焦点状态。
struct Filter {
    lowered: String,
    /// 当前分类页；与查询一起构成「焦点交接」的键。
    page: usize,
    /// 本帧查询是否刚变化：用户正在输入。
    query_changed: bool,
    /// 是否已经把焦点交给某个命中控件。
    focused: bool,
}

impl Filter {
    fn new(query: &str, page: usize) -> Self {
        let lowered = query.trim().to_lowercase();
        let query_changed = FOCUS.with(|slot| {
            let mut state = slot.borrow_mut();
            let query_changed = state.seen_query != lowered;
            if query_changed {
                // 换查询即重新武装：上一个查询交接过焦点的分类不再算数。
                state.handed.clear();
            }
            state.seen_query = lowered.clone();
            query_changed
        });
        Self {
            lowered,
            page,
            query_changed,
            focused: false,
        }
    }

    /// 查询为空时全部可见，否则只显示命中的条目。
    fn visible(&self, item: &Item) -> bool {
        self.lowered.is_empty() || hit(item, &self.lowered)
    }

    /// 该条目是否正是当前查询的命中项。
    fn wants_focus(&self, item: &Item) -> bool {
        !self.lowered.is_empty() && hit(item, &self.lowered)
    }

    /// 把焦点交给第一个命中的控件。
    ///
    /// 三条约束，缺一不可：
    ///
    /// 1. **正在输入时绝不抢**：查询本帧刚变化（用户正在搜索框里打字）时一律
    ///    跳过，搜索框因此始终留得住焦点，能连续输入多个字。
    /// 2. **有输入框握着键盘时绝不抢**：`wants_keyboard_input` 为真说明搜索框
    ///    （或表单里的路径输入框）还在接收键盘输入，一律不夺走焦点。用户点左侧
    ///    分类或搜索结果时，egui 在点击那一帧就已经让出键盘焦点，因此这条不会
    ///    妨碍「选中结果后跳到对应分类并聚焦控件」。
    /// 3. **同一查询 + 同一分类只交一次**：交接过就记下，不再每帧重复
    ///    `request_focus`。
    fn focus(&mut self, ui: &Ui, response: &Response) {
        if self.focused {
            return;
        }
        if self.query_changed {
            // 用户正在输入：这一帧绝不抢焦点。
            return;
        }
        if already_handed(&self.lowered, self.page) {
            return;
        }
        if ui.ctx().wants_keyboard_input() {
            // 搜索框或路径输入框仍在接收键盘：等用户离开输入框再说。
            return;
        }
        self.focused = true;
        response.request_focus();
        mark_handed(&self.lowered, self.page);
    }
}

// ---------------------------------------------------------------------------
// 视图位
// ---------------------------------------------------------------------------

fn bit(bits: u16, index: u32) -> bool {
    bits & (1u16 << index) != 0
}

fn set_bit(bits: &mut u16, index: u32, value: bool) {
    let mask = 1u16 << index;
    if value {
        *bits |= mask;
    } else {
        *bits &= !mask;
    }
}

// ---------------------------------------------------------------------------
// 二次确认状态
// ---------------------------------------------------------------------------

/// 需要用户逐次确认的动作。清理 / 清空历史 / 导入 / 导出 / 恢复默认**不在此列**：
/// 它们只以动作名返回，由 `settings` 统一确认与执行，避免重复确认。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pending {
    Install,
    Uninstall,
}

/// 可注册的压缩包扩展名：严格与 `integration` 的白名单一致。
const ASSOC_EXTENSIONS: [&str; 8] = [".zip", ".7z", ".rar", ".tar", ".gz", ".tgz", ".bz2", ".xz"];

/// 跨帧保留的界面状态：待确认的动作、最近一条提示、文件关联勾选项与预设草稿。
struct UiState {
    pending: Option<Pending>,
    message: String,
    /// 上一帧画的是哪个分类；切换分类即视为离开本轮，丢掉未确认的注册请求。
    page: usize,
    /// 与 [`ASSOC_EXTENSIONS`] 一一对应的勾选状态。
    extensions: [bool; 8],
    /// 注册右键菜单。
    menu: bool,
    /// 注册文件图标。
    icon: bool,
    /// 预设菜单的编辑草稿：首次进入压缩页时从本地文件读入，保存时才写盘。
    presets: crate::presets::Editor,
}

impl UiState {
    fn new() -> Self {
        Self {
            pending: None,
            message: String::new(),
            page: usize::MAX,
            extensions: [true; 8],
            menu: true,
            icon: true,
            presets: crate::presets::Editor::load(),
        }
    }

    /// 已勾选的扩展名列表；空表示用户一个都没选。
    fn selected(&self) -> Vec<&'static str> {
        ASSOC_EXTENSIONS
            .iter()
            .zip(self.extensions.iter())
            .filter(|(_, picked)| **picked)
            .map(|(ext, _)| *ext)
            .collect()
    }

    /// 本次注册要写进右键菜单的预设：编号 1 起，菜单文字取草稿里的方案名。
    ///
    /// 只有保存成功的方案才会出现在菜单里；未保存的改动不会被登记，避免菜单
    /// 指向主程序读不到的编号。菜单关闭时返回空列表。
    fn preset_verbs(&self) -> Vec<(u32, String)> {
        if !self.menu || self.presets.dirty() {
            return Vec::new();
        }
        self.presets
            .items()
            .iter()
            .enumerate()
            .map(|(index, preset)| {
                let number = index as u32 + 1;
                (
                    number,
                    crate::integration::preset_label(number, &preset.name),
                )
            })
            .collect()
    }
}

thread_local! {
    static STATE: RefCell<UiState> = RefCell::new(UiState::new());
}

/// 清掉尚未确认的注册 / 注销请求与残留提示。
///
/// `settings` 在「应用」「确定」「取消」以及关闭窗口时都会调用它：这些操作一旦
/// 发生，上一轮点击留下的待确认请求就不再对应当前草稿，必须丢掉；否则用户下次
/// 打开设置会看到一行没人点出来的「确认注册」并在误点后改注册表。
pub(super) fn clear_pending() {
    STATE.with(|slot| {
        let mut state = slot.borrow_mut();
        state.pending = None;
        state.message.clear();
    });
    // 焦点交接状态同样按「本次打开」重新开始。
    FOCUS.with(|slot| {
        let mut state = slot.borrow_mut();
        state.seen_query.clear();
        state.handed.clear();
    });
    invalidate_usage();
}

/// 确认行的结果。
enum Confirm {
    None,
    Ok,
    Cancel,
}

/// 确认行：一行次要说明 + 主操作 / 取消两个按钮。
fn confirm_row(ui: &mut Ui, question: &str) -> Confirm {
    let mut result = Confirm::None;
    let color = Palette::current(ui.ctx()).text_muted;
    ui.horizontal(|ui| {
        ui.label(RichText::new(question).size(12.0).color(color));
        if primary_button(ui, "确认").clicked() {
            result = Confirm::Ok;
        }
        if secondary_button(ui, "取消").clicked() {
            result = Confirm::Cancel;
        }
    });
    result
}

// ---------------------------------------------------------------------------
// 控件包装
//
// 版面尺度：统一行高、统一列宽，整页看起来像一张 Windows 设置表。
// ---------------------------------------------------------------------------

/// 每行高度（pt）。标签、控件与开关都在这个高度里垂直居中。
const ROW_H: f32 = 36.0;
/// 标签列固定宽度：同一页的所有控件因此共享同一条左基线。
const LABEL_WIDTH: f32 = 200.0;
/// 标签列与控件列之间的留白。
const ROW_GAP: f32 = 10.0;
/// 低于这个宽度就改为「标签在上、控件在下」的两行布局。
const NARROW_ROW: f32 = 380.0;
/// 控件列的最小宽度（尺寸输入框 / 下拉框）。
const FIELD_MIN_WIDTH: f32 = 90.0;
/// 数值框与下拉框的常规宽度。
const FIELD_WIDTH: f32 = 168.0;
/// 「选择…」按钮偏好的宽度，路径输入框据此让出空间。
const PICK_BUTTON: f32 = 78.0;
/// 滑动开关的尺寸与圆角。
const SWITCH_W: f32 = 40.0;
const SWITCH_H: f32 = 20.0;
/// 行与行之间的浅分隔线。
const HAIRLINE: f32 = 1.0;

// ---------------------------------------------------------------------------
// 禁用原因：留在悬停提示里，说明「为什么这一项当前不可用」
// ---------------------------------------------------------------------------

/// 档位不可用。
const REASON_LEVEL: &str = "当前格式没有压缩等级";
/// 固实压缩不可用。
const REASON_SOLID: &str = "固实压缩只对 7Z 有效";
/// 传统分卷不可用。
const REASON_CLASSIC_SPLIT: &str = "传统分卷（.z01 / .z02）只有 ZIP 支持";
/// 分卷大小不可用。
const REASON_SPLIT: &str = "只有 ZIP 与 7Z 支持分卷";
/// 压缩后校验不可用。
const REASON_VERIFY: &str = "当前格式不支持压缩后校验";

/// 两色线性混合，用于滑动开关的过渡。
fn mix(from: egui::Color32, to: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let blend = |a: u8, b: u8| -> u8 {
        (f32::from(a) * (1.0 - t) + f32::from(b) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    egui::Color32::from_rgba_premultiplied(
        blend(from.r(), to.r()),
        blend(from.g(), to.g()),
        blend(from.b(), to.b()),
        blend(from.a(), to.a()),
    )
}

/// 一行底边的浅分隔线；行距因此清楚但不抢眼。
fn hairline(ui: &Ui, rect: egui::Rect) {
    let p = Palette::current(ui.ctx());
    let y = rect.max.y - HAIRLINE;
    ui.painter()
        .hline(rect.x_range(), y, Stroke::new(HAIRLINE, p.separator));
}

/// 行首的标签：左对齐、超长截断，悬停看全称。
fn row_label(ui: &mut Ui, item: &Item, tip: &str) {
    let color = Palette::current(ui.ctx()).body;
    let label =
        ui.add(egui::Label::new(RichText::new(item.label).size(13.0).color(color)).truncate());
    label.on_hover_text(tip);
}

/// 带标签的一行控件的公共骨架。
///
/// `body` 只负责画控件本身，参数是「控件列可用宽度」与「是否为窄布局」；返回值里的
/// [`Response`] 必须是**实际可交互控件**的响应，焦点交接因此始终落在真正接受输入
/// 的那个控件上，而不是标签上。
fn labeled<R>(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    body: impl FnOnce(&mut Ui, f32, bool) -> (Response, R),
) -> Option<R> {
    if !filter.visible(item) {
        return None;
    }
    let want = filter.wants_focus(item);
    let width = ui.available_width();
    let narrow = width < NARROW_ROW;
    let mut out = None;
    if narrow {
        // 窄窗口：标签独占一行，控件占满下面一行，任何标签都不会被压成省略号。
        ui.horizontal(|ui| {
            ui.set_min_height(ROW_H * 0.6);
            row_label(ui, item, item.label);
        });
        let frame = ui.horizontal(|ui| {
            ui.set_min_height(ROW_H);
            let control = width.max(FIELD_MIN_WIDTH);
            let (response, value) = body(ui, control, true);
            if want {
                filter.focus(ui, &response);
            }
            out = Some(value);
        });
        hairline(ui, frame.response.rect);
    } else {
        let label_w = LABEL_WIDTH.min(width * 0.5);
        // 两列之间的实际留白由 `item_spacing` 决定；至少留出 [`ROW_GAP`]。
        let gap = ui.spacing().item_spacing.x.max(ROW_GAP);
        let frame = ui.horizontal(|ui| {
            ui.set_min_height(ROW_H);
            ui.allocate_ui_with_layout(
                egui::vec2(label_w, ROW_H),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| row_label(ui, item, item.label),
            );
            // 控件列宽按实际剩余宽度算：路径输入框 + 「选择…」按钮因此绝不越界。
            let control = (width - label_w - gap).max(FIELD_MIN_WIDTH);
            let (response, value) = body(ui, control, false);
            if want {
                filter.focus(ui, &response);
            }
            out = Some(value);
        });
        hairline(ui, frame.response.rect);
    }
    out
}

/// 滑动开关：关是浅灰轨道，开是主操作蓝，圆点带一点过渡动画。
fn switch(ui: &mut Ui, value: &mut bool, enabled: bool) -> Response {
    let p = Palette::current(ui.ctx());
    // 待确认动作期间整页被 `add_enabled_ui(false)` 包住：此时开关也必须真的不可点。
    let enabled = enabled && ui.is_enabled();
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(SWITCH_W, SWITCH_H), sense);
    let id = response.id.with("newzip.settings.switch");
    if enabled && response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    let on = ui.ctx().animate_bool_with_time(id, *value, 0.12);
    // 关闭态的轨道用主题边框色（深色下是深灰、浅色下是浅灰），开启态用主操作蓝。
    let off = p.border;
    let dim = if enabled { 0.0 } else { 0.55 };
    let track = mix(mix(off, p.accent, on), p.bg, dim);
    let radius = SWITCH_H / 2.0;
    ui.painter()
        .rect_filled(rect, CornerRadius::same(radius as u8), track);
    let knob = mix(egui::Color32::WHITE, p.bg, dim);
    // 圆点在左右两个停靠点之间按动画进度插值。
    let travel = (rect.width() - 2.0 * radius).max(0.0);
    let cx = rect.left() + radius + travel * on;
    ui.painter()
        .circle_filled(egui::pos2(cx, rect.center().y), radius - 3.0, knob);
    if on < 0.5 {
        ui.painter().circle_stroke(
            egui::pos2(cx, rect.center().y),
            radius - 3.0,
            Stroke::new(1.0_f32, p.border),
        );
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect.expand(2.0),
            CornerRadius::same((radius as u8).saturating_add(2)),
            Stroke::new(1.0_f32, p.accent),
            StrokeKind::Outside,
        );
    }
    response
}

/// 布尔项的一整行：标签在左，滑动开关贴右边缘；提示放进悬停。
fn bool_row(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    value: &mut bool,
    enabled: bool,
    tip: &str,
) {
    if !filter.visible(item) {
        return;
    }
    let want = filter.wants_focus(item);
    let width = ui.available_width();
    let narrow = width < NARROW_ROW;
    let mut response = None;
    let frame = if narrow {
        ui.horizontal(|ui| {
            ui.set_min_height(ROW_H * 0.6);
            row_label(ui, item, tip);
        });
        ui.horizontal(|ui| {
            ui.set_min_height(ROW_H);
            response = Some(switch(ui, value, enabled));
        })
    } else {
        let label_w = LABEL_WIDTH.min(width * 0.6);
        ui.horizontal(|ui| {
            ui.set_min_height(ROW_H);
            ui.allocate_ui_with_layout(
                egui::vec2(label_w, ROW_H),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| row_label(ui, item, tip),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                response = Some(switch(ui, value, enabled));
            });
        })
    };
    if let Some(response) = response {
        let response = response.on_hover_text(tip);
        if want {
            filter.focus(ui, &response);
        }
    }
    hairline(ui, frame.response.rect);
}

fn check(ui: &mut Ui, filter: &mut Filter, item: &Item, value: &mut bool) {
    bool_row(ui, filter, item, value, true, item.label);
}

/// 同 [`check`]，但悬停显示更具体的说明。
fn check_tip(ui: &mut Ui, filter: &mut Filter, item: &Item, value: &mut bool, tip: &str) {
    bool_row(ui, filter, item, value, true, tip);
}

/// 同 [`check`]，但可以整项禁用；禁用时不改动草稿，悬停说明原因。
fn check_enabled(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    value: &mut bool,
    enabled: bool,
    reason: &str,
) {
    let tip = if enabled { item.label } else { reason };
    bool_row(ui, filter, item, value, enabled, tip);
}

fn drag(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    range: RangeInclusive<u32>,
    value: &mut u32,
) {
    drag_enabled(ui, filter, item, range, value, true, "可键入，也可拖动调整");
}

/// 同 [`drag`]，但悬停显示更具体的说明。
fn drag_tip(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    range: RangeInclusive<u32>,
    value: &mut u32,
    tip: &str,
) {
    drag_enabled(ui, filter, item, range, value, true, tip);
}

/// 同 [`drag`]，但可以整项禁用；禁用时不改动草稿。
fn drag_enabled(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    range: RangeInclusive<u32>,
    value: &mut u32,
    enabled: bool,
    tip: &str,
) {
    labeled(ui, filter, item, |ui, control, _narrow| {
        let width = control.clamp(FIELD_MIN_WIDTH, FIELD_WIDTH);
        ui.spacing_mut().interact_size.x = width;
        // 禁用时绑定局部副本：控件内部（例如把数值收窄到区间）只会改副本，
        // 不会写回草稿，被禁用的选项因此保持用户原来的取值。
        let mut local = *value;
        let target = if enabled { value } else { &mut local };
        let response = ui.add_enabled(enabled, DragValue::new(target).range(range).speed(1.0));
        let response = if enabled {
            response.on_hover_text(tip)
        } else {
            response.on_disabled_hover_text(tip)
        };
        (response, ())
    });
}

/// 路径类文本：输入框占满控件列，右侧「选择…」按钮始终留在行内。
///
/// 选择按钮走 `crate::file_dialog()`；该函数返回的是对话框对象，必须再调用
/// `pick_folder` / `pick_file` 才会显示并拿回路径。用户取消时（返回 `None`）保持原文本不动。
/// 编辑器那一项选的是可执行程序，其余路径项选的都是目录。
fn text_path(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    value: &mut String,
    hint: &str,
    pick_label: &str,
) {
    let mut pick = false;
    labeled(ui, filter, item, |ui, control, _narrow| {
        // 按钮最多占控件列的 40%，并且始终给输入框留至少 56pt：
        // 窄窗口里两者一起收缩，谁都不会越出右边缘。
        let button = PICK_BUTTON
            .min(control * 0.4)
            .max(40.0)
            .min((control - 56.0).max(40.0));
        let input = (control - button - 8.0).max(40.0);
        let response = ui.add(
            egui::TextEdit::singleline(value)
                .hint_text(hint)
                .desired_width(input),
        );
        if ui
            .add(
                egui::Button::new(RichText::new(pick_label).size(12.5))
                    .min_size(egui::vec2(button, SWITCH_H + 2.0)),
            )
            .clicked()
        {
            pick = true;
        }
        (response, ())
    });
    if pick {
        // `crate::file_dialog()` 返回的是对话框对象，必须调用 `pick_*` 才会显示并返回路径；
        // 编辑器的「选择…」限定可执行程序，其余路径都按目录选择。
        let picked = if item.label == I_EDITOR.label {
            crate::file_dialog()
                .add_filter("可执行程序", &["exe"])
                .pick_file()
        } else {
            crate::file_dialog().pick_folder()
        };
        if let Some(path) = picked {
            *value = path_text(path);
        }
    }
}

/// 把对话框返回的路径转成草稿里的字符串；`PathBuf` 与 `String` 都接受。
fn path_text<P: AsRef<std::path::Path>>(path: P) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// 下拉框：固定宽度、左对齐到控件列，选中值超长时截断。
fn select(
    ui: &mut Ui,
    control: f32,
    id: &str,
    options: &[(&str, u32)],
    value: &mut u32,
) -> Response {
    let text = options
        .iter()
        .find(|(_, code)| *code == *value)
        .map(|(label, _)| *label)
        .unwrap_or("未知");
    let width = control.clamp(FIELD_MIN_WIDTH, FIELD_WIDTH);
    ComboBox::from_id_salt(id)
        .selected_text(RichText::new(text).size(13.0))
        .width(width)
        .show_ui(ui, |ui| {
            for (label, code) in options {
                ui.selectable_value(value, *code, *label);
            }
        })
        .response
}

fn combo(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    id: &str,
    options: &[(&str, u32)],
    value: &mut u32,
) {
    labeled(ui, filter, item, |ui, control, _narrow| {
        let response = select(ui, control, id, options, value);
        (response, ())
    });
}

/// 同 [`combo`]，但悬停显示更具体的说明。
fn combo_tip(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    id: &str,
    options: &[(&str, u32)],
    value: &mut u32,
    tip: &str,
) {
    labeled(ui, filter, item, |ui, control, _narrow| {
        let response = select(ui, control, id, options, value).on_hover_text(tip);
        (response, ())
    });
}

/// 下拉框写进视图位（位为 1 表示第二项）。
fn combo_bit(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    id: &str,
    bits: &mut u16,
    index: u32,
    options: &[(&str, u32)],
) {
    let mut selected = u32::from(bit(*bits, index));
    let drawn = labeled(ui, filter, item, |ui, control, _narrow| {
        let response = select(ui, control, id, options, &mut selected);
        (response, ())
    });
    if drawn.is_some() {
        set_bit(bits, index, selected != 0);
    }
}

/// 开关写进视图位。
fn check_bit(ui: &mut Ui, filter: &mut Filter, item: &Item, bits: &mut u16, index: u32) {
    check_bit_tip(ui, filter, item, bits, index, item.label);
}

/// 同 [`check_bit`]，悬停显示更具体的说明。
fn check_bit_tip(
    ui: &mut Ui,
    filter: &mut Filter,
    item: &Item,
    bits: &mut u16,
    index: u32,
    tip: &str,
) {
    if !filter.visible(item) {
        return;
    }
    let mut value = bit(*bits, index);
    bool_row(ui, filter, item, &mut value, true, tip);
    set_bit(bits, index, value);
}

/// 主操作按钮：蓝色实底，用于当前页最重要的那一步。
fn primary_button(ui: &mut Ui, label: &str) -> Response {
    let p = Palette::current(ui.ctx());
    ui.add(
        egui::Button::new(RichText::new(label).size(13.0).color(p.on_accent))
            .fill(p.accent)
            .stroke(Stroke::new(1.0_f32, p.accent))
            .corner_radius(6)
            .min_size(egui::vec2(96.0, 26.0)),
    )
}

/// 次要按钮：浅底细边框，与主操作同高；深色模式下靠 `panel` / `border` 保持可读。
fn secondary_button(ui: &mut Ui, label: &str) -> Response {
    let p = Palette::current(ui.ctx());
    ui.add(
        egui::Button::new(RichText::new(label).size(13.0).color(p.body))
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6)
            .min_size(egui::vec2(84.0, 26.0)),
    )
}

/// 画一个按钮；返回是否被点击。
fn action_button(ui: &mut Ui, filter: &mut Filter, item: &Item) -> bool {
    action_button_full(ui, filter, item, false)
}

/// 同 [`action_button`]；`primary` 为真时画成蓝色主操作。
fn action_button_full(ui: &mut Ui, filter: &mut Filter, item: &Item, primary: bool) -> bool {
    if !filter.visible(item) {
        return false;
    }
    let want = filter.wants_focus(item);
    let response = if primary {
        primary_button(ui, item.label)
    } else {
        secondary_button(ui, item.label)
    };
    if want {
        filter.focus(ui, &response);
    }
    response.clicked()
}

// ---------------------------------------------------------------------------
// 各分类
// ---------------------------------------------------------------------------

fn render_general(ui: &mut Ui, filter: &mut Filter, opt: &mut Options) {
    check_tip(
        ui,
        filter,
        &I_REMEMBER_SIZE,
        &mut opt.remember_size,
        "下次打开时沿用上次的窗口大小与位置",
    );
    check_tip(
        ui,
        filter,
        &I_MINIMIZE_ON_CLOSE,
        &mut opt.minimize_on_close,
        "点关闭按钮时收进托盘，不退出程序",
    );
    check_tip(
        ui,
        filter,
        &I_NOTIFY,
        &mut opt.notify,
        "压缩或解压结束后弹出系统通知",
    );
    check_tip(
        ui,
        filter,
        &I_AUTO_CLOSE,
        &mut opt.auto_close,
        "任务成功后自动关闭进度窗口",
    );
}

fn render_appearance(
    ui: &mut Ui,
    filter: &mut Filter,
    opt: &mut Options,
    status: &mut bool,
    bits: &mut u16,
) {
    check_tip(
        ui,
        filter,
        &I_DARK,
        &mut opt.dark,
        "深色主题；点「应用」或「确定」后生效",
    );
    drag(ui, filter, &I_FONT_SIZE, 10..=32, &mut opt.font_size);
    drag(ui, filter, &I_ROW_HEIGHT, 16..=64, &mut opt.row_height);
    check_tip(
        ui,
        filter,
        &I_SHOW_SIDEBAR,
        &mut opt.show_sidebar,
        "显示左侧目录树",
    );
    check_tip(ui, filter, &I_SHOW_STATUS, status, "显示窗口底部的状态栏");
    check_bit_tip(
        ui,
        filter,
        &I_EXACT_BYTES,
        bits,
        BIT_EXACT_BYTES,
        "大小按字节显示，不再换算成 KB / MB",
    );
}

fn render_compression(ui: &mut Ui, filter: &mut Filter, opt: &mut Options) {
    combo_tip(
        ui,
        filter,
        &I_FORMAT,
        "newzip.settings.format",
        FORMAT_OPTIONS,
        &mut opt.format,
        "新建任务未指定格式时使用这里的选择",
    );
    // 本帧的格式以控件里的当前值为准（用户可能刚刚改过下拉框）。
    let format = opt.format;
    let level = level_range(format);
    // 档位收窄到该格式实际支持的区间，避免保存一个写出器不认的值。
    opt.compression_level = clamp_level(format, opt.compression_level);
    // 档位说明（算法与分档）只在可用时作为悬停提示，行上不再重复列出。
    drag_enabled(
        ui,
        filter,
        &I_LEVEL,
        level.clone().unwrap_or(0..=9),
        &mut opt.compression_level,
        level.is_some(),
        if level.is_some() {
            level_note(format)
        } else {
            REASON_LEVEL
        },
    );
    check_enabled(
        ui,
        filter,
        &I_SOLID,
        &mut opt.solid,
        supports_solid(format),
        REASON_SOLID,
    );
    check_enabled(
        ui,
        filter,
        &I_CLASSIC_SPLIT,
        &mut opt.classic_split,
        supports_classic_split(format),
        REASON_CLASSIC_SPLIT,
    );
    drag_enabled(
        ui,
        filter,
        &I_SPLIT_MIB,
        0..=MAX_MIB,
        &mut opt.split_mib,
        supports_split(format),
        if supports_split(format) {
            "0 = 不分卷"
        } else {
            REASON_SPLIT
        },
    );
    check_enabled(
        ui,
        filter,
        &I_VERIFY,
        &mut opt.verify_after,
        supports_verify(format),
        REASON_VERIFY,
    );
}

/// 自定义右键预设的编辑区：最多 8 条，编号即右键菜单里的顺序。
///
/// 只改内存草稿；「保存预设」才写 `presets-v1.txt`，注册表菜单要等用户在
/// 「文件关联」页重新注册后才会出现这些编号。密码、密码确认等字段不在预设里，
/// 界面也不提供——预设文件里永远没有密码。
fn render_presets(ui: &mut Ui, filter: &mut Filter, editor: &mut crate::presets::Editor) {
    if !filter.visible(&I_PRESETS) {
        return;
    }
    row_label(
        ui,
        &I_PRESETS,
        "每条预设是一组命名压缩参数；右键菜单只传编号，主程序按编号读取本机预设",
    );

    let count = editor.items().len();
    let mut remove: Option<usize> = None;
    let mut changed = false;
    for index in 0..count {
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            let name = &mut editor.items_mut()[index].name;
            ui.label(
                RichText::new((index + 1).to_string())
                    .size(12.5)
                    .color(Palette::current(ui.ctx()).text_muted),
            );
            changed |= ui
                .add(
                    egui::TextEdit::singleline(name)
                        .hint_text("方案名")
                        .desired_width(180.0),
                )
                .changed();
        });
        // 格式：与设置中心的默认压缩格式同一组代号。
        changed |= ui
            .horizontal(|ui| {
                ui.label(RichText::new("格式").size(12.0));
                let format = &mut editor.items_mut()[index].format;
                let before = *format;
                select(
                    ui,
                    FIELD_WIDTH,
                    &format!("newzip.presets.format.{index}"),
                    FORMAT_OPTIONS,
                    format,
                );
                *format != before
            })
            .inner;
        // 等级：按格式收窄区间；没有档位的格式（TAR）整项禁用。
        let range = level_range(editor.items()[index].format);
        changed |= ui
            .horizontal(|ui| {
                ui.label(RichText::new("等级").size(12.0));
                let level = &mut editor.items_mut()[index].level;
                let before = *level;
                match range.clone() {
                    Some(range) => {
                        ui.add(DragValue::new(level).range(range).speed(1.0));
                    }
                    None => {
                        ui.add_enabled(false, DragValue::new(level));
                    }
                }
                *level != before
            })
            .inner;
        // 分卷、传统分卷、固实、校验：能力以当前格式为准，不支持时禁用。
        changed |= ui
            .horizontal(|ui| {
                let format = editor.items()[index].format;
                let preset = &mut editor.items_mut()[index];
                let before = (
                    preset.split_mib,
                    preset.classic,
                    preset.solid,
                    preset.verify,
                );
                ui.label(RichText::new("分卷 MiB").size(12.0));
                ui.add_enabled(
                    supports_split(format),
                    DragValue::new(&mut preset.split_mib).range(0..=MAX_MIB),
                );
                ui.add_enabled_ui(supports_classic_split(format), |ui| {
                    ui.checkbox(&mut preset.classic, "传统分卷");
                });
                ui.add_enabled_ui(supports_solid(format), |ui| {
                    ui.checkbox(&mut preset.solid, "固实");
                });
                ui.add_enabled_ui(supports_verify(format), |ui| {
                    ui.checkbox(&mut preset.verify, "压缩后校验");
                });
                if ui.small_button("删除").clicked() {
                    remove = Some(index);
                }
                before
                    != (
                        preset.split_mib,
                        preset.classic,
                        preset.solid,
                        preset.verify,
                    )
            })
            .inner;
        ui.separator();
    }

    if changed {
        editor.touch();
    }
    if let Some(index) = remove {
        editor.remove(index);
    }

    ui.horizontal(|ui| {
        let can_add = count < crate::presets::MAX_PRESETS;
        if ui
            .add_enabled(can_add, egui::Button::new("新增预设"))
            .clicked()
            && let Err(error) = editor.add()
        {
            editor.fail(error);
        }
        if ui.button("保存预设").clicked() {
            editor.save();
        }
        if editor.dirty() && ui.button("放弃改动").clicked() {
            editor.reload();
        }
        if editor.dirty() {
            ui.label(
                RichText::new("有未保存的改动")
                    .size(12.0)
                    .color(Palette::current(ui.ctx()).text_muted),
            );
        }
    });
    if !editor.message().is_empty() {
        let color = if editor.failed() {
            Palette::current(ui.ctx()).error
        } else {
            Palette::current(ui.ctx()).text_muted
        };
        ui.label(RichText::new(editor.message()).size(12.0).color(color));
    }
}

fn render_extraction(ui: &mut Ui, filter: &mut Filter, opt: &mut Options) {
    text_path(
        ui,
        filter,
        &I_OUTPUT_DIR,
        &mut opt.output_dir,
        "空 = 压缩包所在目录",
        "选择…",
    );
    check_tip(
        ui,
        filter,
        &I_SMART,
        &mut opt.smart,
        "自动跳过多余的外层目录，直接解到同名文件夹",
    );
    combo_tip(
        ui,
        filter,
        &I_FOLDER_CONFLICT,
        "newzip.settings.folder_conflict",
        FOLDER_CONFLICT_OPTIONS,
        &mut opt.folder_conflict,
        "目标位置已有同名文件夹时的处理方式",
    );
    combo_tip(
        ui,
        filter,
        &I_FILE_CONFLICT,
        "newzip.settings.file_conflict",
        FILE_CONFLICT_OPTIONS,
        &mut opt.file_conflict,
        "「每次询问」在确认之前不会覆盖任何文件",
    );
    check_tip(
        ui,
        filter,
        &I_OPEN_FOLDER,
        &mut opt.open_folder,
        "解压成功后自动打开目标文件夹",
    );
    check_tip(
        ui,
        filter,
        &I_PRESERVE_TIME,
        &mut opt.preserve_time,
        "恢复压缩包里记录的修改时间",
    );
    combo_codepage(ui, filter, &I_CODEPAGE, &mut opt.codepage);
}

fn combo_codepage(ui: &mut Ui, filter: &mut Filter, item: &Item, value: &mut u32) {
    labeled(ui, filter, item, |ui, control, _narrow| {
        let options = &crate::chrome::CODEPAGES;
        let response = select(ui, control, "newzip.settings.codepage", options, value);
        (response, ())
    });
}

fn render_performance(ui: &mut Ui, filter: &mut Filter, opt: &mut Options) -> Option<&'static str> {
    combo(
        ui,
        filter,
        &I_SCHEDULE,
        "newzip.settings.schedule",
        SCHEDULE_OPTIONS,
        &mut opt.schedule,
    );
    threads_row(ui, filter, opt);
    let memory_tip = memory_hint(opt);
    drag_tip(
        ui,
        filter,
        &I_MEMORY,
        0..=MAX_MIB,
        &mut opt.memory_mib,
        memory_tip.as_str(),
    );
    drag_tip(
        ui,
        filter,
        &I_CACHE_LIMIT,
        0..=MAX_MIB,
        &mut opt.cache_mib,
        "临时数据占用上限，超出时先回收闲置缓存",
    );
    drag_tip(
        ui,
        filter,
        &I_LOW_SPACE,
        0..=MAX_MIB,
        &mut opt.low_space_mib,
        "剩余空间低于此值时提醒，0 = 不提醒",
    );
    text_path(
        ui,
        filter,
        &I_TEMP_DIR,
        &mut opt.temp_dir,
        "空 = 系统默认",
        "选择…",
    );

    let mut action = None;
    if filter.visible(&I_CACHE_USAGE) {
        // 缓存占用只列一行摘要：完整报告（目录、可用空间、明细）放进悬停提示，
        // 避免在表单里塞进一大段技术性文字。
        let report = cached_usage(opt);
        let summary = usage_summary(&report);
        labeled(ui, filter, &I_CACHE_USAGE, |ui, _control, _narrow| {
            let text = ui.add(
                egui::Label::new(
                    RichText::new(summary.as_str())
                        .size(13.0)
                        .color(Palette::current(ui.ctx()).text_muted),
                )
                .truncate(),
            );
            (text.on_hover_text(report.as_str()), ())
        });
    }
    // 只回报动作名：确认与执行统一由 `settings` 负责，本模块不清理任何文件。
    if action_button(ui, filter, &I_CLEAN_CACHE) {
        action = Some("clean");
        // 清理后下一次进来重新统计，其余时间沿用缓存。
        invalidate_usage();
    }
    action
}

/// 并发路数的实际上限：0 按默认路数，自动调度不超过 8 路，手动调度不超过 32 路。
fn threads_cap(opt: &Options) -> u32 {
    let threads = if opt.threads == 0 {
        DEFAULT_THREADS
    } else {
        opt.threads
    };
    let schedule_cap = if opt.schedule == 0 {
        AUTO_MAX_THREADS
    } else {
        MAX_THREADS
    };
    threads.min(schedule_cap)
}

/// 按内存预算推算普通 ZIP 解压的并发路数；`None` 表示未设上限、沿用引擎默认。
///
/// 这只是**预算**：每路按 [`PER_TASK_MIB`] 估算，内存吃紧时引擎会降低并发，
/// 而不是把上限当成硬性拒绝条件。`threads` 为 0 时按默认路数计算，
/// 自动调度最多 8 路、手动调度最多 32 路；内存预算再多也至少给 1 路。
fn concurrency_budget(opt: &Options) -> Option<u32> {
    if opt.memory_mib == 0 {
        return None;
    }
    let by_memory = (opt.memory_mib / PER_TASK_MIB).max(1);
    Some(threads_cap(opt).min(by_memory))
}

/// 解压并发数量的说明：0 的含义、可设范围，自动调度时再补一句实际上限。
///
/// 这段文字直接画在行下，任何窗口宽度下都能看到（换行而非截断），
/// 悬停提示用的是同一段文字，因此两处说法不会不一致。
fn threads_hint(schedule: u32) -> String {
    let mut text = format!("0 = 默认 {DEFAULT_THREADS} 路 · 可设 1–{MAX_THREADS} 路");
    if schedule == 0 {
        text.push_str(&format!(" · 自动调度最多 {AUTO_MAX_THREADS} 路"));
    }
    text
}

/// 并发数量一行：数值框照旧可键入、可拖动，行下常驻一句简短说明。
fn threads_row(ui: &mut Ui, filter: &mut Filter, opt: &mut Options) {
    let tip = threads_hint(opt.schedule);
    let drawn = labeled(ui, filter, &I_THREADS, |ui, control, _narrow| {
        let width = control.clamp(FIELD_MIN_WIDTH, FIELD_WIDTH);
        ui.spacing_mut().interact_size.x = width;
        let response = ui.add(
            DragValue::new(&mut opt.threads)
                .range(0..=MAX_THREADS)
                .speed(1.0),
        );
        (response.on_hover_text(tip.clone()), ())
    });
    if drawn.is_some() {
        row_note(ui, threads_hint(opt.schedule).as_str());
    }
}

/// 行下的小字说明：与控件列左对齐，宽度不够时换行，绝不截断。
fn row_note(ui: &mut Ui, text: &str) {
    let color = Palette::current(ui.ctx()).text_muted;
    let width = ui.available_width();
    let indent = if width >= NARROW_ROW {
        ui.spacing().item_spacing.x.max(ROW_GAP) + LABEL_WIDTH.min(width * 0.5)
    } else {
        0.0
    };
    ui.horizontal(|ui| {
        ui.add_space(indent);
        ui.add(egui::Label::new(RichText::new(text).size(12.0).color(color)).wrap());
    });
}

/// 内存上限的悬停说明：把估算路数写进提示，行上不再单独占一行说明。
fn memory_hint(opt: &Options) -> String {
    match concurrency_budget(opt) {
        Some(by_threads) => {
            format!("并发内存预算：每路约 {PER_TASK_MIB} MiB，当前上限约 {by_threads} 路；0 = 自动")
        }
        None => format!("并发内存预算：每路约 {PER_TASK_MIB} MiB；0 = 自动"),
    }
}

// ---------------------------------------------------------------------------
// 缓存用量：避免每帧扫目录
// ---------------------------------------------------------------------------

/// 缓存用量的复用窗口。目录统计要遍历磁盘，设置窗口每帧都算会让界面发卡，
/// 因此同一个临时目录 + 缓存上限在窗口内只统计一次。
const USAGE_TTL: Duration = Duration::from_secs(3);

struct UsageCache {
    key: (String, u32),
    at: Option<Instant>,
    text: String,
}

thread_local! {
    static USAGE: RefCell<UsageCache> = const {
        RefCell::new(UsageCache {
            key: (String::new(), 0),
            at: None,
            text: String::new(),
        })
    };
}

/// 只在这些输入变化或超过 [`USAGE_TTL`] 时重新统计缓存占用。
fn cached_usage(opt: &Options) -> String {
    let key = (opt.temp_dir.clone(), opt.cache_mib);
    USAGE.with(|slot| {
        let mut cache = slot.borrow_mut();
        let fresh = cache.at.is_some_and(|at| at.elapsed() < USAGE_TTL);
        if fresh && cache.key == key {
            return cache.text.clone();
        }
        let text = crate::cache::inspect(opt);
        cache.key = key;
        cache.at = Some(Instant::now());
        cache.text = text.clone();
        text
    })
}

/// 让下一次读取重新统计（清理缓存、切换临时目录后调用）。
fn invalidate_usage() {
    USAGE.with(|slot| slot.borrow_mut().at = None);
}

/// 从 [`crate::cache::inspect`] 的只读报告里挑出一行摘要显示在表单上；
/// 详情（目录、卷剩余空间、逐项计数、清理规则）全部留在悬停提示里。
///
/// 报告里没有「当前占用」行时退回第一行，任何情况下都不会返回空串里带换行的内容。
fn usage_summary(report: &str) -> String {
    let line = report
        .lines()
        .find(|line| line.starts_with("当前占用"))
        .or_else(|| report.lines().next())
        .unwrap_or("")
        .trim();
    // 只保留「在用 / 可清理」两项，其余计数放悬停，避免行内文字过长。
    if let Some(rest) = line.strip_prefix("当前占用：") {
        let mut parts = rest.split('，');
        let used = parts.next().unwrap_or("").trim();
        let freeable = parts.next().unwrap_or("").trim();
        if !used.is_empty() {
            return if freeable.is_empty() {
                used.to_owned()
            } else {
                format!("{used} · {freeable}")
            };
        }
    }
    line.to_owned()
}

/// 可选标签（chip）：选中为浅蓝底 + 蓝边，未选中为浅底细边，用于多选格式。
///
/// 选中态本身就说明状态，不再额外挂悬浮提示，保持版面安静。
fn chip(ui: &mut Ui, label: &str, value: &mut bool) {
    let p = Palette::current(ui.ctx());
    let fill = if *value { p.selected } else { p.panel };
    let stroke = if *value { p.accent } else { p.border };
    let ink = if *value { p.accent } else { p.text_muted };
    let response = ui.add(
        egui::Button::new(RichText::new(label).size(12.5).color(ink))
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, stroke))
            .corner_radius(6)
            .min_size(egui::vec2(52.0, 26.0)),
    );
    if response.clicked() {
        *value = !*value;
    }
}

fn render_association(
    ui: &mut Ui,
    filter: &mut Filter,
    state: &mut UiState,
) -> Option<&'static str> {
    let mut action = None;
    if filter.visible(&I_ASSOC_FORMATS) {
        row_label(ui, &I_ASSOC_FORMATS, "勾选要关联到本程序的压缩格式");
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
            for (index, ext) in ASSOC_EXTENSIONS.iter().enumerate() {
                chip(ui, ext, &mut state.extensions[index]);
            }
        });
        ui.add_space(4.0);
        ui.separator();
    }
    check_tip(
        ui,
        filter,
        &I_ASSOC_MENU,
        &mut state.menu,
        "在资源管理器右键菜单中显示 NewZip 的解压 / 压缩项",
    );
    check_tip(
        ui,
        filter,
        &I_ASSOC_ICON,
        &mut state.icon,
        "让系统把这类文件显示成 NewZip 图标",
    );
    if filter.visible(&I_REGISTER) || filter.visible(&I_UNREGISTER) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if action_button_full(ui, filter, &I_REGISTER, true) {
                state.pending = Some(Pending::Install);
            }
            if action_button_full(ui, filter, &I_UNREGISTER, false) {
                state.pending = Some(Pending::Uninstall);
            }
        });
        ui.label(
            egui::RichText::new(
                "注册文件关联会在当前用户下加入右键菜单和“打开方式”候选，不会改变默认应用。\n\
                 注销文件关联只删除本程序确认写入、且仍指向当前 NewZip 的注册项。",
            )
            .size(12.0)
            .color(egui::Color32::from_gray(120)),
        );
    }
    let pending = state.pending;
    match pending {
        Some(Pending::Install) => {
            let selected = state.selected();
            let menu = state.menu;
            let icon = state.icon;
            let question = if selected.is_empty() {
                "尚未选择任何格式：至少勾选一个，确认后才会注册。".to_owned()
            } else {
                format!("注册当前用户的文件关联（{}）？", selected.join(" "))
            };
            match confirm_row(ui, question.as_str()) {
                Confirm::Ok => {
                    state.pending = None;
                    // 注册只写本安装自己的 HKCU 键值；一次确认只执行一次。
                    state.message = if selected.is_empty() {
                        "请先勾选至少一个压缩格式。".to_owned()
                    } else {
                        match crate::integration::install_selected_with_presets(
                            &selected,
                            menu,
                            icon,
                            &state.preset_verbs(),
                        ) {
                            Ok(()) => "已注册所选文件关联。".to_owned(),
                            Err(error) => format!("注册失败：{error}"),
                        }
                    };
                }
                Confirm::Cancel => state.pending = None,
                Confirm::None => {}
            }
        }
        Some(Pending::Uninstall) => {
            match confirm_row(ui, "注销文件关联？只删除本安装自己写入的注册表项。")
            {
                Confirm::Ok => {
                    state.pending = None;
                    state.message = match crate::integration::uninstall() {
                        Ok(()) => "已注销文件关联。".to_owned(),
                        Err(error) => format!("注销失败：{error}"),
                    };
                }
                Confirm::Cancel => state.pending = None,
                Confirm::None => {}
            }
        }
        None => {}
    }
    if action_button(ui, filter, &I_SYSTEM) {
        action = Some("system");
    }
    action
}

fn render_security(
    ui: &mut Ui,
    filter: &mut Filter,
    opt: &mut Options,
    keep_recent: &mut bool,
) -> Option<&'static str> {
    check_tip(
        ui,
        filter,
        &I_SCAN_FIRST,
        &mut opt.scan_first,
        "打开压缩包前先交给系统 AMSI 扫描，命中即阻止",
    );
    drag_tip(
        ui,
        filter,
        &I_SCAN_MIB,
        1..=MAX_MIB,
        &mut opt.scan_mib,
        "超出此体积不再预扫描；至少 1 MiB",
    );
    check_tip(
        ui,
        filter,
        &I_MARK_ZONE,
        &mut opt.mark_zone,
        "给释放出来的文件打上「来自网络」标记",
    );
    check_tip(
        ui,
        filter,
        &I_CLEANUP,
        &mut opt.cleanup,
        "退出时删除本次留在临时目录的明文",
    );
    check_tip(
        ui,
        filter,
        &I_BACKUP_PROMPT,
        &mut opt.backup_prompt,
        "每次修改前的确认框会列出将要创建的 .bak 路径；关闭只省略这一行提示，备份照旧执行",
    );
    check_tip(
        ui,
        filter,
        &I_KEEP_RECENT,
        keep_recent,
        "关闭并应用时会清空已保存的最近记录",
    );

    // 只回报动作名：确认与清空由 `settings` 统一执行。
    let mut action = None;
    if action_button(ui, filter, &I_CLEAR_HISTORY) {
        action = Some("clear_history");
    }
    action
}

fn render_viewing(ui: &mut Ui, filter: &mut Filter, opt: &mut Options, bits: &mut u16) {
    combo_bit(
        ui,
        filter,
        &I_VIEW_MODE,
        "newzip.settings.view_mode",
        bits,
        BIT_ICONS,
        VIEW_MODE_OPTIONS,
    );
    check_bit_tip(
        ui,
        filter,
        &I_TREE,
        bits,
        BIT_TREE,
        "在浏览区左侧显示目录树",
    );
    check_bit(ui, filter, &I_COL_COMPRESSED, bits, BIT_COL_COMPRESSED);
    check_bit(ui, filter, &I_COL_SIZE, bits, BIT_COL_SIZE);
    check_bit(ui, filter, &I_COL_KIND, bits, BIT_COL_KIND);
    check_bit(ui, filter, &I_COL_METHOD, bits, BIT_COL_METHOD);
    check_bit(ui, filter, &I_EXTRA_TIME, bits, BIT_EXTRA);
    check_bit(ui, filter, &I_EXTRA_CIPHER, bits, BIT_EXTRA + 1);
    check_bit(ui, filter, &I_EXTRA_CRC, bits, BIT_EXTRA + 2);
    check_bit(ui, filter, &I_EXTRA_ATTR, bits, BIT_EXTRA + 3);
    check_bit(ui, filter, &I_EXTRA_NOTE, bits, BIT_EXTRA + 4);
    check(ui, filter, &I_VIEWER_FIT, &mut opt.viewer_fit);
    combo_tip(
        ui,
        filter,
        &I_TEXT_ENCODING,
        "newzip.settings.text_encoding",
        TEXT_ENCODING_OPTIONS,
        &mut opt.text_encoding,
        "只影响内置文本查看器；文件名解释由「文件名代码页」决定",
    );
    text_path(
        ui,
        filter,
        &I_EDITOR,
        &mut opt.editor,
        "空 = 未指定",
        "选择程序…",
    );
}

fn render_advanced(ui: &mut Ui, filter: &mut Filter, opt: &mut Options) -> Option<&'static str> {
    check_tip(
        ui,
        filter,
        &I_EXPERIMENTAL,
        &mut opt.experimental,
        "双击 EXE 时询问是否进入游戏按需启动；每次仍需现场确认",
    );
    check_tip(
        ui,
        filter,
        &I_DIAGNOSTICS,
        &mut opt.diagnostics,
        "记录排查用的运行日志；不包含压缩包内容",
    );

    // 导入 / 导出 / 恢复默认都只回报动作名，确认与执行统一交给 `settings`。
    let mut action = None;
    if filter.visible(&I_EXPORT) || filter.visible(&I_IMPORT) || filter.visible(&I_RESET) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if action_button(ui, filter, &I_EXPORT) {
                action = Some("export");
            }
            if action_button(ui, filter, &I_IMPORT) {
                action = Some("import");
            }
            if action_button(ui, filter, &I_RESET) {
                action = Some("reset");
            }
        });
    }
    action
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 绘制第 `page` 个分类的表单。
///
/// `query` 非空时只显示命中的条目，并把焦点交给第一个命中的控件。
/// 返回值是需要调用方执行的动作名：`system`（打开 Windows 默认应用设置）、
/// `clean`（清理缓存）、`clear_history`（清空最近记录）、`import`、`export`、
/// `reset`（恢复默认）。后五个只回报动作名，**确认与执行由 `settings` 统一负责**，
/// 本模块不再自行确认或直接执行。
pub(super) fn render(
    ui: &mut Ui,
    page: usize,
    query: &str,
    opt: &mut Options,
    status: &mut bool,
    keep_recent: &mut bool,
    bits: &mut u16,
) -> Option<&'static str> {
    let mut filter = Filter::new(query, page);
    // `RefCell` 的借用守卫不能跨出 `with` 闭包（生命周期不够长），
    // 因此整个绘制过程都写在闭包里，闭包返回动作名。
    STATE.with(|slot| {
        let mut state = slot.borrow_mut();
        // 切到别的分类后，上一页点出来的待确认请求不再对应眼前这一页：
        // 直接丢弃，避免它悄悄跟随到其它分类。
        if state.page != page {
            state.page = page;
            state.pending = None;
        }
        // 需要调用方执行的动作名；只有产生动作的分类才会写入它。
        let mut action: Option<&'static str> = None;

        if !state.message.is_empty() {
            ui.label(
                RichText::new(state.message.as_str())
                    .size(12.0)
                    .color(Palette::current(ui.ctx()).text_muted),
            );
            ui.separator();
        }

        match page {
            0 => {
                render_general(ui, &mut filter, opt);
            }
            1 => {
                render_appearance(ui, &mut filter, opt, status, bits);
            }
            2 => {
                render_compression(ui, &mut filter, opt);
                render_presets(ui, &mut filter, &mut state.presets);
            }
            3 => {
                render_extraction(ui, &mut filter, opt);
            }
            4 => {
                action = render_performance(ui, &mut filter, opt);
            }
            5 => {
                action = render_association(ui, &mut filter, &mut state);
            }
            6 => {
                action = render_security(ui, &mut filter, opt, keep_recent);
            }
            7 => {
                render_viewing(ui, &mut filter, opt, bits);
            }
            8 => {
                action = render_advanced(ui, &mut filter, opt);
            }
            _ => {}
        }
        action
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Context, FullOutput, Pos2, RawInput, Rect, Vec2};

    /// 画一帧，返回输出与本帧返回的动作。
    fn draw(
        page: usize,
        query: &str,
        opt: &mut Options,
        status: &mut bool,
        keep_recent: &mut bool,
        bits: &mut u16,
    ) -> (FullOutput, Option<&'static str>) {
        draw_sized(900.0, 700.0, page, query, opt, status, keep_recent, bits)
    }

    /// 指定窗口尺寸画一帧；用于验证窄窗口下的布局。
    #[allow(clippy::too_many_arguments)]
    fn draw_sized(
        width: f32,
        height: f32,
        page: usize,
        query: &str,
        opt: &mut Options,
        status: &mut bool,
        keep_recent: &mut bool,
        bits: &mut u16,
    ) -> (FullOutput, Option<&'static str>) {
        let ctx = Context::default();
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height))),
            ..Default::default()
        };
        let mut action = None;
        let output = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                action = render(ui, page, query, opt, status, keep_recent, bits);
            });
        });
        (output, action)
    }

    /// 收集本帧画出的全部文字。
    ///
    /// 画出来的每段文字都是一个 [`egui::Shape::Text`]，文字本身在
    /// `text.galley.text()` 里（egui 0.33：`galley` 是 `Arc<Galley>`）。
    fn texts(output: &FullOutput) -> String {
        let mut out = String::new();
        for clipped in &output.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                out.push_str(text.galley.text());
                out.push('\n');
            }
        }
        out
    }

    #[test]
    fn association_state_covers_every_supported_extension() {
        let state = UiState::new();
        // 默认全选，且顺序与 integration 白名单一致。
        assert_eq!(
            state.selected(),
            vec![".zip", ".7z", ".rar", ".tar", ".gz", ".tgz", ".bz2", ".xz"]
        );
        assert!(state.menu && state.icon);
        assert_eq!(ASSOC_EXTENSIONS.len(), state.extensions.len());

        // 取消勾选后不再出现在注册列表里。
        let mut state = UiState::new();
        state.extensions[0] = false;
        state.extensions[4] = false;
        assert_eq!(
            state.selected(),
            vec![".7z", ".rar", ".tar", ".tgz", ".bz2", ".xz"]
        );

        // 全部取消即为空：表单只提示，不注册。
        let mut state = UiState::new();
        state.extensions = [false; 8];
        assert!(state.selected().is_empty());
    }

    #[test]
    fn association_page_draws_every_extension_and_both_switches() {
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        let (output, action) = draw(5, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        let text = texts(&output);
        for ext in ASSOC_EXTENSIONS {
            assert!(text.contains(ext), "{ext} 未画出：{text}");
        }
        assert!(text.contains("注册右键菜单"), "{text}");
        assert!(text.contains("注册文件图标"), "{text}");
        // 只是画控件：未点击时不得返回任何动作，也不得改动草稿。
        assert!(action.is_none());
        assert_eq!(opt, Options::default());
    }

    #[test]
    fn experimental_label_names_the_actual_behaviour() {
        assert!(I_EXPERIMENTAL.label.contains("实验性功能"));
        assert!(I_EXPERIMENTAL.label.contains("EXE"));
        assert!(I_EXPERIMENTAL.label.contains("游戏"));
        assert!(I_EXPERIMENTAL.label.contains("确认"));
        assert!(matches(8, "实验"));
    }

    #[test]
    fn pages_follow_plan_order() {
        assert_eq!(PAGES.len(), 9);
        assert_eq!(PAGES[0], "常规设置");
        assert_eq!(PAGES[1], "外观与界面");
        assert_eq!(PAGES[4], "性能设置");
        assert_eq!(PAGES[8], "高级设置");
    }

    /// 行高与开关尺寸落在「精致、紧凑」的区间里，且标签列给控件留出足够宽度。
    ///
    /// 这些尺度全是编译期常量，断言因此放进 `const` 块：改动常量时在编译期就失败，
    /// 也避免 clippy 把恒真的运行时断言当成可疑代码。
    #[test]
    fn row_metrics_keep_rows_compact_and_aligned() {
        const _: () = {
            // 行高 32–38pt。
            assert!(ROW_H as u32 >= 32);
            assert!(ROW_H as u32 <= 38);
            // 标签列不能太窄。
            assert!(LABEL_WIDTH as u32 >= 180);
            // 标签列 + 留白 + 控件列必须放得进宽布局。
            assert!(
                LABEL_WIDTH as u32 + ROW_GAP as u32 + FIELD_MIN_WIDTH as u32 <= NARROW_ROW as u32
            );
            // 滑动开关应为横向胶囊。
            assert!(SWITCH_W as u32 > SWITCH_H as u32);
            // 选择按钮要有可点击宽度。
            assert!(PICK_BUTTON as u32 >= 56);
        };
    }

    /// 缓存报告在表单上只显示一行摘要，完整报告留给悬停提示。
    #[test]
    fn usage_summary_keeps_the_row_short() {
        let report = "应用缓存目录：C:\\Temp\\NewZip\\cache\n\
                      所在卷可用空间：120.0 GiB\n\
                      当前占用：在用总量 1.5 GiB，可清理 200.0 MiB（2 项），移交保留 0 项，进程在用 1 项，待确认 0 项，受保护（无标记，不触碰）0 B（0 项）\n\
                      清理只删除有所有权标记的文件或空目录。";
        let summary = usage_summary(report);
        assert!(summary.contains("在用总量"), "{summary}");
        assert!(summary.contains("可清理 200.0 MiB"), "{summary}");
        assert!(!summary.contains('\n'), "摘要必须是一行：{summary}");
        assert!(!summary.contains("应用缓存目录"), "{summary}");
        // 报告里没有「当前占用」行时退回第一行，绝不返回空白。
        assert_eq!(usage_summary("只有一行\n第二行"), "只有一行");
        assert_eq!(usage_summary(""), "");
    }

    #[test]
    fn matches_uses_labels_and_aliases() {
        // 标题命中。
        assert!(matches(0, "通知"));
        assert!(matches(1, "字体"));
        assert!(matches(4, "并发"));
        // 别名命中。
        assert!(matches(0, "提醒"));
        assert!(matches(2, "solid"));
        assert!(matches(7, "crc32"));
        assert!(matches(8, "diagnostics"));
        // 跨页不命中。
        assert!(!matches(0, "字体"));
        assert!(!matches(3, "通知"));
        // 越界分类没有任何条目。
        assert!(!matches(9, "通知"));
    }

    #[test]
    fn empty_query_matches_every_page() {
        for page in 0..PAGES.len() {
            assert!(matches(page, ""));
            assert!(matches(page, "   "));
        }
    }

    #[test]
    fn bit_helpers_only_touch_the_target_bit() {
        let mut bits = 0b1010u16;
        set_bit(&mut bits, BIT_TREE, true);
        assert_eq!(bits, 0b1011);
        // 清掉「压缩后大小」列（位 3），其余位不动。
        set_bit(&mut bits, BIT_COL_COMPRESSED, false);
        assert_eq!(bits, 0b0011);
        assert!(bit(bits, BIT_TREE));
        assert!(!bit(bits, BIT_COL_COMPRESSED));
        // 置位 / 清位互不干扰：再开回位 3 后与只开位 0、1 的位图一致。
        set_bit(&mut bits, BIT_COL_COMPRESSED, true);
        assert_eq!(bits, 0b1011);
        assert!(bit(bits, BIT_COL_COMPRESSED));
        assert!(!bit(bits, BIT_COL_METHOD));
        // 默认视图位：树形列表与四个内置列开启，精确字节与大图标关闭。
        assert_eq!(DEFAULT_VIEW_BITS, 121);
        assert_eq!(DEFAULT_VIEW_BITS, 0b111_1001);
        assert!(bit(DEFAULT_VIEW_BITS, BIT_TREE));
        assert!(!bit(DEFAULT_VIEW_BITS, BIT_EXACT_BYTES));
        assert!(!bit(DEFAULT_VIEW_BITS, BIT_ICONS));
        assert!(bit(DEFAULT_VIEW_BITS, BIT_COL_COMPRESSED));
        assert!(bit(DEFAULT_VIEW_BITS, BIT_COL_METHOD));
        assert!(!bit(DEFAULT_VIEW_BITS, BIT_EXTRA));
    }

    #[test]
    fn every_page_renders_without_touching_the_draft() {
        for page in 0..PAGES.len() {
            let mut opt = Options::default();
            let mut status = true;
            let mut keep_recent = false;
            let mut bits = DEFAULT_VIEW_BITS;
            let (output, action) =
                draw(page, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
            assert!(action.is_none(), "第 {page} 页不应返回动作");
            assert_eq!(opt, Options::default(), "第 {page} 页不应改动草稿");
            assert!(status);
            assert!(!keep_recent);
            assert_eq!(bits, DEFAULT_VIEW_BITS);
            assert!(!texts(&output).is_empty(), "第 {page} 页没有画出任何控件");
        }
    }

    #[test]
    fn search_hides_unmatched_items_and_keeps_the_hit() {
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        let (output, action) = draw(
            0,
            "通知",
            &mut opt,
            &mut status,
            &mut keep_recent,
            &mut bits,
        );
        let text = texts(&output);
        assert!(text.contains("任务完成通知"), "{text}");
        assert!(!text.contains("记住窗口大小"), "{text}");
        assert!(action.is_none());
    }

    /// 「启动时显示首页」已移除：常规模块里不再画它，搜索「启动 / 首页」也不命中。
    #[test]
    fn removed_show_home_item_is_gone_from_the_form_and_search() {
        assert!(!matches(0, "启动"));
        assert!(!matches(0, "首页"));
        assert!(!matches(0, "startup"));
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        let (output, action) = draw(0, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        let text = texts(&output);
        assert!(!text.contains("启动时显示首页"), "{text}");
        assert!(text.contains("记住窗口大小"), "{text}");
        assert!(action.is_none());
        // 旧键 `show_home` 仍保留在 `Options` 里（读旧文件不会报错），只是不再展示。
        assert!(Options::default().show_home);
    }

    #[test]
    fn alias_only_query_still_finds_the_control() {
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        let (output, _) = draw(
            8,
            "diagnostics",
            &mut opt,
            &mut status,
            &mut keep_recent,
            &mut bits,
        );
        let text = texts(&output);
        assert!(text.contains("诊断日志"), "{text}");
        assert!(!text.contains("实验性功能"), "{text}");
    }

    #[test]
    fn out_of_range_page_draws_nothing() {
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        let (output, action) = draw(99, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        assert!(action.is_none());
        assert!(texts(&output).is_empty());
    }

    /// 同一个「查询 + 分类」只交出一次焦点：此后不得再 `request_focus`，
    /// 否则搜索框每帧都被抢走，用户无法继续输入。
    #[test]
    fn focus_is_handed_only_once_per_query_and_page() {
        reset_focus_state();

        // 查询 + 分类第一次出现：尚未交出焦点。
        assert!(!already_handed("通知", 0));
        mark_handed("通知", 0);
        // 同一组合：焦点早已交出，此后每一帧都不再重复请求。
        assert!(already_handed("通知", 0));
        assert!(already_handed("通知", 0));

        // 换一个分类：重新武装，可以再次交出焦点。
        assert!(!already_handed("通知", 1));
        mark_handed("通知", 1);
        assert!(already_handed("通知", 1));
        // 换回原分类：先前那次交接仍然算数（同一组合只交一次）。
        assert!(already_handed("通知", 0));

        // 换查询：重新武装，旧查询的交接记录一并作废。
        assert!(!already_handed("字体", 0));
        drop(Filter::new("字体", 0));
        assert!(
            !already_handed("通知", 0),
            "换查询后旧查询的交接记录必须清空"
        );

        reset_focus_state();
        assert!(!already_handed("通知", 0));
    }

    /// 连续多帧用同一个查询绘制表单：命中项照样画出来，但焦点只交一次，
    /// 不会每帧把搜索框的焦点抢走。
    #[test]
    fn repeated_frames_with_the_same_query_do_not_regrab_focus() {
        reset_focus_state();
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;

        // 第一帧：查询刚变化（用户正在输入），绝不抢焦点。
        let (first, _) = draw(
            0,
            "通知",
            &mut opt,
            &mut status,
            &mut keep_recent,
            &mut bits,
        );
        assert!(texts(&first).contains("任务完成通知"));
        assert!(!already_handed("通知", 0), "正在输入时不得抢焦点");

        // 第二帧：查询未变、搜索框也没有键盘输入，交接一次焦点。
        let (second, _) = draw(
            0,
            "通知",
            &mut opt,
            &mut status,
            &mut keep_recent,
            &mut bits,
        );
        assert!(texts(&second).contains("任务完成通知"));
        assert!(already_handed("通知", 0));

        // 第三帧起：命中项照样画出来，但焦点不再被抢走。
        let (third, _) = draw(
            0,
            "通知",
            &mut opt,
            &mut status,
            &mut keep_recent,
            &mut bits,
        );
        assert!(texts(&third).contains("任务完成通知"));
        assert!(already_handed("通知", 0));

        reset_focus_state();
    }

    #[test]
    fn compression_options_follow_the_selected_format() {
        // ZIP：档位 0–9，支持分卷与传统分卷，但没有固实压缩。
        assert_eq!(level_range(0), Some(0..=9));
        assert!(supports_classic_split(0));
        assert!(supports_split(0));
        assert!(!supports_solid(0));
        assert!(supports_verify(0));
        // 7Z：支持固实，支持分卷，但没有传统分卷。
        assert_eq!(level_range(1), Some(0..=9));
        assert!(supports_solid(1));
        assert!(supports_split(1));
        assert!(!supports_classic_split(1));
        // TAR 只打包：没有档位，也不分卷。
        assert_eq!(level_range(2), None);
        assert!(!supports_split(2));
        // 单文件压缩格式同样有档位（与 7z 的 -mx 分档一致）。
        assert_eq!(level_range(3), Some(0..=9));
        assert_eq!(level_range(4), Some(0..=9));
        assert_eq!(level_range(5), Some(0..=9));
        assert!(supports_verify(3));
        // 未知格式一律不提供可选项。
        assert_eq!(level_range(99), None);
        assert!(!supports_verify(99));
        // 收窄只落在支持的区间里；TAR 与未知格式保持原值。
        assert_eq!(clamp_level(0, 15), 9);
        assert_eq!(clamp_level(0, 5), 5);
        assert_eq!(clamp_level(2, 15), 15);
        assert_eq!(clamp_level(99, 15), 15);
    }

    #[test]
    fn level_note_names_the_algorithm_and_its_range() {
        assert!(level_note(0).contains("deflate"));
        assert!(level_note(0).contains("标准"));
        assert!(level_note(1).contains("LZMA2"));
        assert!(level_note(2).contains("不压缩"));
        assert!(level_note(3).contains("deflate"));
        assert!(level_note(4).contains("bzip2"));
        assert!(level_note(5).contains("LZMA2"));
        assert!(level_note(99).contains("未知格式"));
    }

    #[test]
    fn compression_page_explains_disabled_items_for_the_format() {
        let mut opt = Options {
            format: 2, // TAR
            ..Options::default()
        };
        let expected = opt.clone();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        let (output, action) = draw(2, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        let text = texts(&output);
        assert!(action.is_none());
        // 行上只保留标签与控件，长说明让位给悬停提示。
        assert!(text.contains("压缩等级"), "{text}");
        assert!(!text.contains("TAR 只打包不压缩"), "说明应移到悬停：{text}");
        // 不适用的项目仍然写明原因，只是写在悬停提示里。
        assert!(level_note(2).contains("不压缩"));
        assert!(REASON_LEVEL.contains("没有压缩等级"));
        assert!(REASON_SOLID.contains("7Z"));
        assert!(REASON_CLASSIC_SPLIT.contains("ZIP"));
        assert!(REASON_SPLIT.contains("ZIP 与 7Z"));
        assert!(REASON_VERIFY.contains("不支持"));
        // 绘制不得改动草稿（禁用项的开关保持原值）。
        assert_eq!(opt, expected);
    }

    /// 说明性文字不再堆在表单里：被精简掉的长句不得再出现在设置页上。
    #[test]
    fn removed_explanatory_notes_stay_off_the_pages() {
        const REMOVED: [&str; 6] = [
            "状态栏显示在「外观与界面」",
            "主题在点击「应用」或「确定」后生效",
            "同名文件默认每次询问",
            "缓存用量与清理入口在「性能设置」",
            "文本内容编码只影响查看器",
            "设置中心不提供永久授权",
        ];
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        for page in 0..PAGES.len() {
            let (output, _) = draw(page, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
            let text = texts(&output);
            for gone in REMOVED {
                assert!(
                    !text.contains(gone),
                    "第 {page} 页仍在画旧说明「{gone}」：{text}"
                );
            }
        }
    }

    #[test]
    fn level_is_clamped_into_the_supported_range() {
        let mut opt = Options {
            format: 0, // ZIP：0–9
            compression_level: 15,
            ..Options::default()
        };
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        let _ = draw(2, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        assert_eq!(opt.compression_level, 9, "ZIP 最高 9 档");
        // TAR 没有档位，不做任何收窄。
        opt.format = 2;
        opt.compression_level = 15;
        let _ = draw(2, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        assert_eq!(opt.compression_level, 15);
        // 合法档位原样保留。
        opt.format = 0;
        opt.compression_level = 5;
        let _ = draw(2, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        assert_eq!(opt.compression_level, 5);
    }

    #[test]
    fn memory_budget_is_an_estimate_not_a_limit() {
        let mut opt = Options::default();
        // 未设上限：沿用引擎默认。
        assert_eq!(concurrency_budget(&opt), None);
        // 128 MiB / 每路 32 MiB = 4 路。
        opt.memory_mib = 128;
        assert_eq!(concurrency_budget(&opt), Some(4));
        // 手动并发更小时取较小者。
        opt.threads = 2;
        assert_eq!(concurrency_budget(&opt), Some(2));
        // 上限极小时仍给 1 路（估算下限，不是拒绝）。
        opt.memory_mib = 1;
        opt.threads = 0;
        assert_eq!(concurrency_budget(&opt), Some(1));
        assert_eq!(PER_TASK_MIB, 32);
    }

    /// 并发数量为 0 时按默认 4 路计算；自动调度最多 8 路，手动调度最多 32 路。
    #[test]
    fn concurrency_budget_follows_zero_auto_and_manual_threads() {
        let mut opt = Options {
            memory_mib: 4_096,
            ..Options::default()
        };
        // 0 路 = 默认 4 路（自动调度再受 8 路上限约束，这里不构成限制）。
        opt.threads = 0;
        opt.schedule = 0;
        assert_eq!(threads_cap(&opt), DEFAULT_THREADS);
        assert_eq!(concurrency_budget(&opt), Some(4));

        // 0 路 + 手动调度：仍是默认 4 路。
        opt.schedule = 1;
        assert_eq!(concurrency_budget(&opt), Some(4));

        // 自动调度最多 8 路，即便手动填了 32 路。
        opt.schedule = 0;
        opt.threads = 32;
        assert_eq!(threads_cap(&opt), AUTO_MAX_THREADS);
        assert_eq!(concurrency_budget(&opt), Some(8));

        // 手动调度下 32 路照旧生效。
        opt.schedule = 2;
        assert_eq!(threads_cap(&opt), MAX_THREADS);
        assert_eq!(concurrency_budget(&opt), Some(32));

        // 手动值小于调度上限时原样采用。
        opt.threads = 3;
        assert_eq!(concurrency_budget(&opt), Some(3));

        // 内存预算始终至少给 1 路。
        opt.memory_mib = 1;
        opt.threads = 0;
        opt.schedule = 1;
        assert_eq!(concurrency_budget(&opt), Some(1));

        // 未配置内存上限：沿用引擎默认，不推算。
        opt.memory_mib = 0;
        assert_eq!(concurrency_budget(&opt), None);
    }

    /// 说明文字本身：0 的含义、可设范围，自动调度时才补充 8 路上限。
    #[test]
    fn threads_hint_explains_zero_and_the_auto_cap() {
        let auto = threads_hint(0);
        assert!(auto.contains("0 = 默认 4 路"), "{auto}");
        assert!(auto.contains("可设 1–32 路"), "{auto}");
        assert!(auto.contains("自动调度最多 8 路"), "{auto}");
        // 手动调度下不再提自动上限，避免多余提示。
        let manual = threads_hint(1);
        assert!(manual.contains("0 = 默认 4 路"), "{manual}");
        assert!(!manual.contains("自动调度"), "{manual}");
    }

    /// 性能页把说明画在行下，窄窗口下换行而不是截断；标签与搜索照旧可用。
    #[test]
    fn threads_row_shows_the_hint_and_survives_narrow_windows() {
        for width in [900.0, 240.0] {
            let mut opt = Options::default();
            let mut status = true;
            let mut keep_recent = false;
            let mut bits = DEFAULT_VIEW_BITS;
            let (output, _) = draw_sized(
                width,
                700.0,
                4,
                "",
                &mut opt,
                &mut status,
                &mut keep_recent,
                &mut bits,
            );
            let text = texts(&output);
            assert!(text.contains("解压并发数量"), "{width}: {text}");
            assert!(text.contains("0 = 默认 4 路"), "{width}: {text}");
            assert!(text.contains("可设 1–32 路"), "{width}: {text}");
            assert!(text.contains("自动调度最多 8 路"), "{width}: {text}");
        }
        // 搜索仍然命中这一项。
        assert!(matches(4, "并发"));
    }

    #[test]
    fn repeated_frames_reuse_the_cached_usage_report() {
        invalidate_usage();
        let mut opt = Options::default();
        let first = cached_usage(&opt);
        assert!(!first.is_empty());
        // 同一帧内重复读取：不再扫目录，直接复用上一次的结果。
        assert_eq!(first, cached_usage(&opt));
        assert_eq!(first, cached_usage(&opt));
        // 换了缓存上限就必须重新统计（结果仍是可展示的报告）。
        opt.cache_mib = 7;
        let refreshed = cached_usage(&opt);
        assert!(!refreshed.is_empty());
        // 新结果同样被缓存。
        assert_eq!(refreshed, cached_usage(&opt));
        // 显式失效后再次统计仍可用（清理缓存后的路径）。
        invalidate_usage();
        assert!(!cached_usage(&opt).is_empty());
        invalidate_usage();
    }

    #[test]
    fn clear_pending_drops_an_unconfirmed_registration() {
        reset_focus_state();
        STATE.with(|slot| {
            let mut state = slot.borrow_mut();
            state.pending = Some(Pending::Install);
            state.message = "残留提示".to_owned();
        });
        clear_pending();
        STATE.with(|slot| {
            let state = slot.borrow();
            assert!(state.pending.is_none(), "应用 / 取消后不得残留待确认注册");
            assert!(state.message.is_empty());
        });
        assert!(!already_handed("通知", 0));
    }

    #[test]
    fn switching_page_drops_the_pending_registration() {
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        // 先画「文件关联」页制造一个待确认请求。
        let _ = draw(5, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        STATE.with(|slot| slot.borrow_mut().pending = Some(Pending::Install));
        // 切到别的分类后，这个请求不再跟随。
        let _ = draw(0, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        STATE.with(|slot| assert!(slot.borrow().pending.is_none()));
        clear_pending();
    }

    /// 每个带标签控件的分类：绘制后标签必须真的出现在画面上，
    /// 否则用户看到一排没有标题的输入框。
    #[test]
    fn every_labelled_control_draws_its_label() {
        // 分类 1、2、3、4、7 是数值 / 文本 / 下拉控件所在页。
        let cases: [(usize, &[&str]); 5] = [
            (1, &["界面字体大小", "列表行高"]),
            (2, &["默认压缩格式", "压缩等级", "默认分卷大小（MiB）"]),
            (
                3,
                &[
                    "默认解压位置",
                    "同名目录处理",
                    "同名文件处理",
                    "文件名代码页",
                ],
            ),
            (
                4,
                &[
                    "ZIP 并行调度策略",
                    "解压并发数量",
                    "内存使用上限（MiB）",
                    "缓存上限（MiB）",
                    "低空间提醒阈值（MiB）",
                    "临时目录",
                ],
            ),
            (7, &["默认浏览方式", "文本内容编码", "外部编辑器程序"]),
        ];
        for (page, labels) in cases {
            let mut opt = Options::default();
            let mut status = true;
            let mut keep_recent = false;
            let mut bits = DEFAULT_VIEW_BITS;
            let (output, action) =
                draw(page, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
            let text = texts(&output);
            assert!(action.is_none());
            for label in labels {
                assert!(
                    text.contains(label),
                    "第 {page} 页没有画出标签「{label}」：\n{text}"
                );
            }
        }
    }

    /// 路径类输入旁边有「选择…」按钮，且文本可以手改（仍然画得出输入框）。
    #[test]
    fn path_fields_offer_a_picker_and_stay_editable() {
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        for page in [3usize, 4, 7] {
            let (output, _) = draw(page, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
            let text = texts(&output);
            assert!(text.contains("选择"), "第 {page} 页缺少选择按钮：{text}");
        }
        // 手改的文本照旧保留（绘制不覆盖草稿）。
        opt.output_dir = "D:\\out".to_owned();
        let expected = opt.clone();
        let _ = draw(3, "", &mut opt, &mut status, &mut keep_recent, &mut bits);
        assert_eq!(opt, expected);
        assert_eq!(path_text("D:\\out"), "D:\\out");
    }

    /// 窄窗口下标签仍然完整可见（不会被压成省略号或整行消失）。
    #[test]
    fn narrow_window_keeps_labels_readable() {
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        let (output, _) = draw_sized(
            240.0,
            700.0,
            2,
            "",
            &mut opt,
            &mut status,
            &mut keep_recent,
            &mut bits,
        );
        let text = texts(&output);
        assert!(text.contains("默认压缩格式"), "{text}");
        assert!(text.contains("压缩等级"), "{text}");
        // 窄窗口只换布局，不得改动草稿。
        assert_eq!(opt, Options::default());
    }

    /// 搜索过滤对带标签的控件同样生效：不命中的行连标签一起消失。
    #[test]
    fn filtering_also_hides_the_label() {
        let mut opt = Options::default();
        let mut status = true;
        let mut keep_recent = false;
        let mut bits = DEFAULT_VIEW_BITS;
        let (output, _) = draw(
            2,
            "压缩等级",
            &mut opt,
            &mut status,
            &mut keep_recent,
            &mut bits,
        );
        let text = texts(&output);
        assert!(text.contains("压缩等级"), "{text}");
        assert!(!text.contains("默认压缩格式"), "{text}");
        assert!(!text.contains("ZIP 使用传统分卷方式"), "{text}");
    }
}
