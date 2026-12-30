//! 命名压缩预设：一组可复用的压缩参数，供右键菜单按编号调用。
//!
//! 设计约束（对应《Bandizip 对齐实施方案》6.1）：
//!
//! * 菜单只传**方案编号**和一个路径，绝不传命令文本或其他参数；编号在
//!   主程序里对照本文件校验，越界或文件损坏一律拒绝，不猜、不回退到默认。
//! * 独立文件 `presets-v1.txt`，与设置中心其它文件同目录；写入复用
//!   [`crate::more::write_atomic`] 的「同目录临时文件 + rename」。
//! * **不保存密码**：预设只描述格式、等级、分卷、固实与校验；密码永远只在
//!   任务内存里，进不了本文件，也进不了注册表命令行。
//! * 读取逐项回退：版本不符整体回默认（空列表）；单个坏值丢弃该项并截断，
//!   绝不把半条方案交给菜单。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use newzip::Format;

/// 独立文件名。
const FILE_NAME: &str = "presets-v1.txt";
/// 文件大小上限：超过即视为损坏，绝不读取。八条方案远小于此值。
const MAX_BYTES: u64 = 16 * 1024;
/// 最多可定义的方案数。菜单项也随之最多 8 条。
pub(super) const MAX_PRESETS: usize = 8;
/// 方案名的字节上限。
pub(super) const MAX_NAME_BYTES: usize = 48;
/// 分卷大小的允许上限（MiB），与设置中心一致。
const MAX_SPLIT_MIB: u32 = 1_048_576;

/// 一条命名预设。字段与 `options::Options` 里参与创建的子集一一对应。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Preset {
    /// 用户起的名字，显示在右键菜单与设置页里。
    pub name: String,
    /// 0 ZIP、1 7Z、2 TAR、3 GZIP、4 BZIP2、5 XZ。
    pub format: u32,
    /// 压缩等级 0–9。
    pub level: u32,
    /// 分卷大小（MiB）；0 表示不分卷。
    pub split_mib: u32,
    /// ZIP 专用：传统 `.z01 … .zip` 布局。
    pub classic: bool,
    /// 7Z 固实。
    pub solid: bool,
    /// 压缩后校验。
    pub verify: bool,
}

impl Default for Preset {
    fn default() -> Self {
        Self {
            name: String::new(),
            format: 0,
            level: 5,
            split_mib: 0,
            classic: false,
            solid: true,
            verify: false,
        }
    }
}

/// 独立文件路径：与外观设置同目录、独立文件名。
pub(super) fn file_path() -> Option<PathBuf> {
    let settings = crate::more::settings_path()?;
    let dir = settings.parent()?;
    if dir.as_os_str().is_empty() {
        return None;
    }
    Some(dir.join(FILE_NAME))
}

/// 规范化并校验方案名：去首尾空白、拒绝空串、控制符、超长与重名。
///
/// `taken` 是已接受的名字（大小写不敏感比较）；失败返回面向用户的原因。
pub(super) fn clean_name(raw: &str, taken: &[String]) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("方案名不能为空".to_owned());
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(format!("方案名不能超过 {MAX_NAME_BYTES} 字节"));
    }
    if name.chars().any(|ch| ch.is_control()) {
        return Err("方案名不能包含换行或控制字符".to_owned());
    }
    if taken.iter().any(|other| other.eq_ignore_ascii_case(name)) {
        return Err(format!("已有同名方案「{name}」"));
    }
    Ok(name.to_owned())
}

impl Preset {
    /// 逐项校验；返回第一个问题的说明。格式与能力组合在这里先拦一次，
    /// 真正开始压缩时 `capabilities::validate_create_plan` 仍会再校验。
    pub(super) fn validate(&self) -> Result<(), String> {
        clean_name(self.name.as_str(), &[])?;
        if self.level > 9 {
            return Err(format!("压缩等级 {} 超出 0–9", self.level));
        }
        if self.split_mib > MAX_SPLIT_MIB {
            return Err(format!("分卷大小 {} MiB 超过上限", self.split_mib));
        }
        let format = Format::from_code(self.format);
        if format_code(format) != self.format {
            return Err(format!("未知压缩格式代号 {}", self.format));
        }
        if self.level != 0 && !newzip::supports_level(format) {
            return Err(format!("{} 不支持压缩等级", format.label()));
        }
        if self.solid && !newzip::supports_solid(format) {
            return Err(format!("{} 不支持固实压缩", format.label()));
        }
        if self.split_mib != 0 && !newzip::supports_split(format) {
            return Err(format!("{} 不支持分卷", format.label()));
        }
        if self.classic && !newzip::supports_classic_split(format) {
            return Err(format!("{} 不支持传统分卷", format.label()));
        }
        if self.verify && !newzip::supports_verify(format) {
            return Err(format!("{} 不支持压缩后校验", format.label()));
        }
        Ok(())
    }

    /// 把方案映射到一份只用于本次的选项快照：其余字段沿用设置中心的值。
    ///
    /// 密码、临时目录、编辑器、默认输出目录等都不在方案里，也不会被覆盖。
    pub(super) fn apply_to(&self, base: &crate::options::Options) -> crate::options::Options {
        let mut options = base.clone();
        options.format = self.format;
        options.compression_level = self.level;
        options.split_mib = self.split_mib;
        options.classic_split = self.classic;
        options.solid = self.solid;
        options.verify_after = self.verify;
        options
    }
}

/// `Format::from_code` 对未知代号回退 ZIP，这里反向确认代号是否原样保留。
fn format_code(format: Format) -> u32 {
    Format::ALL
        .iter()
        .position(|candidate| *candidate == format)
        .map_or(u32::MAX, |index| index as u32)
}

/// 只取名字，供注册表菜单与界面提示使用。
pub(super) fn names(presets: &[Preset]) -> Vec<String> {
    presets.iter().map(|preset| preset.name.clone()).collect()
}

/// 设置页里的编辑草稿：内存里改，点「保存预设」才写盘。
///
/// 菜单编号就是这里的位置（1 起），保存成功后才可能被右键菜单使用；
/// 未保存的改动绝不会写进注册表，也绝不会被 `--pack-preset` 读到。
pub(super) struct Editor {
    items: Vec<Preset>,
    /// 自上次读盘 / 保存以来是否改过（界面据此提示「未保存」）。
    dirty: bool,
    /// 最近一条读盘、保存或校验结果，`error` 区分失败。
    message: String,
    error: bool,
}

impl Editor {
    /// 从默认位置读入；文件缺失或损坏时是空列表，并在提示里说明。
    pub(super) fn load() -> Self {
        let items = load();
        let message = if items.is_empty() {
            "尚未定义预设：新增一条并保存后即可在右键菜单里使用。".to_owned()
        } else {
            String::new()
        };
        Self {
            items,
            dirty: false,
            message,
            error: false,
        }
    }

    pub(super) fn items(&self) -> &[Preset] {
        &self.items
    }

    pub(super) fn items_mut(&mut self) -> &mut Vec<Preset> {
        &mut self.items
    }

    pub(super) fn dirty(&self) -> bool {
        self.dirty
    }

    pub(super) fn message(&self) -> &str {
        &self.message
    }

    pub(super) fn failed(&self) -> bool {
        self.error
    }

    /// 用户改了任意字段：只标记「未保存」，不写盘。
    pub(super) fn touch(&mut self) {
        self.dirty = true;
        self.error = false;
        self.message.clear();
    }

    /// 记录一条失败提示（例如已满 8 条时再新增）。
    pub(super) fn fail(&mut self, message: String) {
        self.error = true;
        self.message = message;
    }

    /// 追加一条默认方案；已满 [`MAX_PRESETS`] 条时返回原因。
    pub(super) fn add(&mut self) -> Result<(), String> {
        if self.items.len() >= MAX_PRESETS {
            return Err(format!("最多只能定义 {MAX_PRESETS} 条预设"));
        }
        let taken = names(&self.items);
        // 默认名依次避让，用户随后可以改成任意名字。
        let mut index = self.items.len() + 1;
        let name = loop {
            let candidate = format!("预设 {index}");
            if !taken
                .iter()
                .any(|other| other.eq_ignore_ascii_case(&candidate))
            {
                break candidate;
            }
            index += 1;
        };
        self.items.push(Preset {
            name,
            ..Preset::default()
        });
        self.dirty = true;
        self.error = false;
        self.message.clear();
        Ok(())
    }

    /// 删除第 `index` 条（0 起）；越界时什么都不做。
    pub(super) fn remove(&mut self, index: usize) {
        if index < self.items.len() {
            self.items.remove(index);
            self.dirty = true;
            self.error = false;
            self.message.clear();
        }
    }

    /// 校验并原子写入：失败时草稿与旧文件都保持原样，只更新提示。
    pub(super) fn save(&mut self) {
        match save(&self.items) {
            Ok(()) => {
                self.dirty = false;
                self.error = false;
                self.message = format!(
                    "已保存 {} 条预设；到「文件关联」页重新注册后右键菜单才会更新。",
                    self.items.len()
                );
            }
            Err(error) => {
                self.error = true;
                self.message = format!("保存失败：{error}");
            }
        }
    }

    /// 放弃改动，重新读盘。
    pub(super) fn reload(&mut self) {
        let fresh = Self::load();
        *self = fresh;
    }
}

/// 从默认位置读取。文件缺失、超限、非 UTF-8 或版本不符时返回空列表。
pub(super) fn load() -> Vec<Preset> {
    match file_path() {
        Some(path) => load_from(path.as_path()),
        None => Vec::new(),
    }
}

/// 读取并解析；任何整体性错误都回空列表，绝不报错打断启动。
pub(super) fn load_from(path: &Path) -> Vec<Preset> {
    let Ok(metadata) = std::fs::metadata(path) else {
        return Vec::new();
    };
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    decode(&text).unwrap_or_default()
}

/// 先校验再原子写入。任一方案非法或写入失败都返回错误，旧文件保持不动。
pub(super) fn save(presets: &[Preset]) -> Result<(), String> {
    if presets.len() > MAX_PRESETS {
        return Err(format!("最多只能保存 {MAX_PRESETS} 条预设"));
    }
    for (index, preset) in presets.iter().enumerate() {
        preset
            .validate()
            .map_err(|error| format!("第 {} 条预设：{error}", index + 1))?;
    }
    let path = file_path().ok_or_else(|| "无法定位预设文件目录".to_owned())?;
    crate::more::write_atomic(path.as_path(), encode(presets).as_str())
        .map_err(|error| format!("无法保存预设文件：{error}"))
}

/// 序列化为纯文本。绝不写出密码：结构里也没有这个字段。
fn encode(presets: &[Preset]) -> String {
    let mut body = String::from("version=1\n");
    body.push_str(&format!("count={}\n", presets.len()));
    for (index, preset) in presets.iter().enumerate() {
        body.push_str(&format!("preset.{index}.name={}\n", preset.name));
        body.push_str(&format!("preset.{index}.format={}\n", preset.format));
        body.push_str(&format!("preset.{index}.level={}\n", preset.level));
        body.push_str(&format!("preset.{index}.split={}\n", preset.split_mib));
        body.push_str(&format!(
            "preset.{index}.classic={}\n",
            if preset.classic { "true" } else { "false" }
        ));
        body.push_str(&format!(
            "preset.{index}.solid={}\n",
            if preset.solid { "true" } else { "false" }
        ));
        body.push_str(&format!(
            "preset.{index}.verify={}\n",
            if preset.verify { "true" } else { "false" }
        ));
    }
    body
}

/// 严格解析。返回 `None` 表示整体作废（缺版本行、版本不符或方案数异常）。
///
/// 单个坏值只影响该项：名字非法、数值越界或格式代号未知时，从该条起截断，
/// 保证留下的编号与写入时的顺序一致——右键菜单里的编号因此绝不会错位。
fn decode(input: &str) -> Option<Vec<Preset>> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut version_ok = false;
    let mut count: Option<usize> = None;
    let mut slots: BTreeMap<usize, Preset> = BTreeMap::new();
    let mut bad: Option<usize> = None;

    for raw in input.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if key == "version" {
            version_ok = value == "1";
            continue;
        }
        if key == "count" {
            count = value.parse::<usize>().ok().filter(|n| *n <= MAX_PRESETS);
            continue;
        }
        let Some(rest) = key.strip_prefix("preset.") else {
            continue;
        };
        let Some((index, field)) = rest.split_once('.') else {
            continue;
        };
        let Ok(index) = index.parse::<usize>() else {
            continue;
        };
        if index >= MAX_PRESETS {
            continue;
        }
        let slot = slots.entry(index).or_default();
        let parsed = match field {
            "name" => clean_name(value, &[]).map(|name| slot.name = name),
            "format" => value
                .parse::<u32>()
                .ok()
                .filter(|code| *code <= 5)
                .map(|code| slot.format = code)
                .ok_or_else(|| "未知压缩格式代号".to_owned()),
            "level" => value
                .parse::<u32>()
                .ok()
                .filter(|level| *level <= 9)
                .map(|level| slot.level = level)
                .ok_or_else(|| "压缩等级超出 0–9".to_owned()),
            "split" => value
                .parse::<u32>()
                .ok()
                .filter(|mib| *mib <= MAX_SPLIT_MIB)
                .map(|mib| slot.split_mib = mib)
                .ok_or_else(|| "分卷大小越界".to_owned()),
            "classic" => parse_bool(value)
                .map(|flag| slot.classic = flag)
                .ok_or_else(|| "传统分卷取值非法".to_owned()),
            "solid" => parse_bool(value)
                .map(|flag| slot.solid = flag)
                .ok_or_else(|| "固实取值非法".to_owned()),
            "verify" => parse_bool(value)
                .map(|flag| slot.verify = flag)
                .ok_or_else(|| "校验取值非法".to_owned()),
            // 未知字段（含 password 之类的历史遗留）一律忽略。
            _ => Ok(()),
        };
        if parsed.is_err() && bad.is_none_or(|first| index < first) {
            bad = Some(index);
        }
    }

    if !version_ok {
        return None;
    }
    let count = count?;
    let stop = bad.unwrap_or(count).min(count);
    let mut presets = Vec::with_capacity(stop);
    for index in 0..stop {
        let Some(preset) = slots.remove(&index) else {
            // 编号空洞：从这里截断，保证菜单编号与列表顺序一致。
            break;
        };
        if preset.name.is_empty() {
            break;
        }
        presets.push(preset);
    }
    // 同名方案只保留最先出现的一条，避免菜单里出现两个一样的名字。
    let mut unique: Vec<Preset> = Vec::with_capacity(presets.len());
    for preset in presets {
        if unique
            .iter()
            .any(|kept| kept.name.eq_ignore_ascii_case(&preset.name))
        {
            continue;
        }
        unique.push(preset);
    }
    Some(unique)
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Preset> {
        vec![
            Preset {
                name: "发邮件用 ZIP".to_owned(),
                format: 0,
                level: 9,
                split_mib: 20,
                classic: true,
                solid: false,
                verify: true,
            },
            Preset {
                name: "移动盘 7Z".to_owned(),
                format: 1,
                level: 7,
                split_mib: 0,
                classic: false,
                solid: true,
                verify: false,
            },
        ]
    }

    #[test]
    fn roundtrip_preserves_every_field_and_order() {
        let presets = sample();
        let text = encode(&presets);
        assert_eq!(decode(&text), Some(presets.clone()));
        // 文本里绝不会出现密码字段。
        assert!(!text.contains("password"));
        assert!(!text.contains("secret"));
    }

    #[test]
    fn missing_version_is_rejected_wholesale() {
        assert_eq!(decode("count=1\npreset.0.name=a\n"), None);
        assert_eq!(decode("version=2\ncount=1\npreset.0.name=a\n"), None);
        assert_eq!(decode("version=1\n"), None, "缺 count 同样整体作废");
        assert_eq!(
            decode("version=1\ncount=99\npreset.0.name=a\n"),
            None,
            "方案数超过上限即拒绝"
        );
    }

    #[test]
    fn bad_value_truncates_from_that_index() {
        // 第 1 条合法、第 2 条等级非法：保留第 1 条，编号不会错位。
        let text = "version=1\ncount=3\n\
                    preset.0.name=a\npreset.0.level=3\n\
                    preset.1.name=b\npreset.1.level=42\n\
                    preset.2.name=c\npreset.2.level=5\n";
        let presets = decode(text).expect("version ok");
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].name, "a");
    }

    #[test]
    fn gap_truncates_so_menu_numbers_stay_aligned() {
        let text = "version=1\ncount=3\n\
                    preset.0.name=a\n\
                    preset.2.name=c\n";
        let presets = decode(text).expect("version ok");
        assert_eq!(presets.len(), 1, "缺 1 号时从空洞处截断");
        assert_eq!(presets[0].name, "a");
    }

    #[test]
    fn duplicate_names_keep_the_first() {
        let text = "version=1\ncount=2\n\
                    preset.0.name=方案\npreset.0.level=1\n\
                    preset.1.name=方案\npreset.1.level=9\n";
        let presets = decode(text).expect("version ok");
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].level, 1);
    }

    #[test]
    fn unknown_keys_and_password_are_ignored() {
        let text = "version=1\ncount=1\n\
                    preset.0.name=a\npassword=hunter2\npreset.0.password=hunter2\n\
                    recent=C:\\secret\n";
        let presets = decode(text).expect("version ok");
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].name, "a");
    }

    #[test]
    fn clean_name_rejects_empty_long_control_and_duplicates() {
        assert!(clean_name("  ", &[]).is_err());
        assert!(clean_name(&"x".repeat(MAX_NAME_BYTES + 1), &[]).is_err());
        assert!(clean_name("a\nb", &[]).is_err());
        assert!(clean_name("方案", &["方案".to_owned()]).is_err());
        assert_eq!(clean_name("  方案  ", &[]).unwrap(), "方案");
    }

    #[test]
    fn validate_rejects_capability_mismatches() {
        let mut preset = Preset {
            name: "tar 分卷".to_owned(),
            format: 2,
            level: 0,
            split_mib: 10,
            ..Preset::default()
        };
        assert!(preset.validate().is_err(), "TAR 不能分卷");
        preset.split_mib = 0;
        preset.level = 5;
        assert!(preset.validate().is_err(), "TAR 没有压缩等级");
        preset.level = 0;
        preset.solid = true;
        assert!(preset.validate().is_err(), "TAR 不支持固实");
        preset.solid = false;
        assert!(preset.validate().is_ok());
        preset.format = 9;
        assert!(preset.validate().is_err(), "未知格式代号");
    }

    #[test]
    fn apply_to_overrides_only_creation_fields() {
        let base = crate::options::Options {
            format: 1,
            compression_level: 1,
            output_dir: r"D:\out".to_owned(),
            temp_dir: r"D:\tmp".to_owned(),
            ..crate::options::Options::default()
        };
        let options = sample()[0].apply_to(&base);
        assert_eq!(options.format, 0);
        assert_eq!(options.compression_level, 9);
        assert_eq!(options.split_mib, 20);
        assert!(options.classic_split);
        assert!(options.verify_after);
        assert!(!options.solid);
        // 与创建无关的本机设置原样保留。
        assert_eq!(options.output_dir, r"D:\out");
        assert_eq!(options.temp_dir, r"D:\tmp");
    }

    #[test]
    fn save_then_load_roundtrip_through_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        crate::more::write_atomic(path.as_path(), encode(&sample()).as_str()).unwrap();
        assert_eq!(load_from(path.as_path()), sample());
        // 超限文件整体回空，不读取。
        std::fs::write(path.as_path(), vec![b'x'; (MAX_BYTES + 1) as usize]).unwrap();
        assert!(load_from(path.as_path()).is_empty());
        // 文件缺失同样回空。
        assert!(load_from(dir.path().join("missing.txt").as_path()).is_empty());
    }

    #[test]
    fn names_returns_display_order() {
        assert_eq!(
            names(&sample()),
            vec!["发邮件用 ZIP".to_owned(), "移动盘 7Z".to_owned()]
        );
    }
}
