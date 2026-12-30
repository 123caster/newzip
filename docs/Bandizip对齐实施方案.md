# NewZip 对齐 Bandizip 8.03 完整实施方案

Windows x64 · 2026-12-29 · 基于工作区 39adc04（未提交修改）与 [Bandizip 功能与实现方案](Bandizip功能与实现方案.md) 的逐项对照整理

## 执行进度（2026-12-29 更新）

| 工作包 | 状态 | 说明 |
| --- | --- | --- |
| 0.x 验收欠账 | ⏳ 未开始 | 需实机/人工复核环境，未执行 |
| 1.1 共享格式能力表 | ✅ 代码完成 | 新建 `src/capabilities.rs`；`Format` 编码 + 读/写/编辑/分卷/加密/AMSI 能力查询 + 组合校验；`lib.rs` 导出；门禁与测试通过 |
| 1.2 GUI 分卷 ZIP 加密 | ✅ 代码完成 | `extras.rs` 密码控件 + 命令行加密分卷往返测试；传统分卷校验走 7z 引擎（测试 `#[ignore]`） |
| 1.3 原生 ZIP 压缩级别 | ✅ 代码完成 | `ZipOptions` 贯穿创建与采样；CLI `--level 0-9`；GUI 三档；0 收敛为 1；门禁与测试通过 |
| 1.4 创建保留 mtime/外部属性 | ✅ 代码完成 | `create.rs` 写入条目 DOS 时间（Windows 本地时区换算、2 秒粒度）；单文件/并行/采样/AES 四路径测试通过；门禁与测试通过 |
| 2.1 解压选中项等三条路径补 Zone | ✅ 代码完成 | `actions.rs` 已接入；实机像素验收欠账在阶段 0 |
| 2.2 自解压前缀传播 Zone | ✅ 代码完成 | `newzip-sfx.rs` 已接入；实机验收欠账在阶段 0 |
| 2.3 外部编辑临时文件与修复产出补 Zone | ✅ 代码完成 | `external.rs`/`repair.rs` 已接入；实机验收欠账在阶段 0 |
| 2.4 分卷合并空间预检与取消 | ✅ 代码完成 | `merge_volumes` 加 `GetDiskFreeSpaceExW` 预检（不足时创建输出前拒绝）与 `cancel` 标志（逐卷、逐块检查）；`extract_controlled`/GUI 批量解压对数字分卷透传取消；库测试覆盖空间不足/恰好够用/预取消/中途取消无残留 |
| 2.5 嵌套包只读浏览 | ✅ 代码完成 | `src/nested.rs` 三道预算（深度 8 / 64 MiB / 30 秒）+ 临时副本只读层；GUI 双击归档条目进层、返回恢复上层；库 7 项单测 + 全量 325 lib 通过 |
| 3.1 外部编辑保存回包显式化 | ✅ 代码完成 | 运行中「检查变化」、原包被替换时「另存为副本…」；新增 3 项测试；实机验收欠账在阶段 0 |
| 3.2 包内编辑前备份提示 | ✅ 代码完成 | 首次改包前一次「即将修改压缩包」提示列出 `.bak` 绝对路径 + 「不再提示」；新增设置项 `backup_prompt`（仅本机，导入忽略）；4 项测试覆盖提示门控、持久化失败、确认前后原包字节与「中断后从备份找回」 |
| 3.3 ZIP 编辑扩展到加密条目 | ✅ 代码完成 | `edit.rs` 逐条标记加密、原样搬运密文；删/改名/替换加密条目统一拒绝；`zip_encryption_flags` + `read_only_entries` 供界面预检；全链路不用密码。新增 5 项测试 |
| 4.1 TGZ 一步解压 | ✅ 代码完成 | 新建 `src/tarstream.rs`（TAR 结构校验）与 `src/seven/solid.rs`（进程内解码 + 内层读取）；`.tgz/.tbz/.tbz2/.txz` 内层为 TAR 时直接列出/取流/解压，不留中间 TAR；内层非 TAR 退回原单流路径；空间预检、取消、`selected` 全链路；新增 29 项测试，CLI 真实 `.tgz` 端到端通过 |
| 4.2 RAR / 7Z 转 ZIP | ✅ 代码完成 | 新增 `src/convert.rs`：源包只读 → 隔离目录解出 → 重建临时 ZIP → 重新打开逐项核对 → 不覆盖发布；失败/取消/空间不足不留半成品。命令行 `newzip convert`，界面「文件 → 另存为 ZIP…」含「用同一密码加密新 ZIP」（默认不勾选）。新增 10 项测试与 CLI 端到端（7z/TAR/RAR5/加密 7z） |
| 4.3 ZIPX / LZH 只读 | ✅ 代码完成 | `zip` 打开 `deflate64`/`xz`/`ppmd`/`zstd`；新增 [`zipx.rs`](../src/zipx.rs) 按方法编号判定并给出「编号 + 名称」拒绝文案；LZH 按文件头方法串识别后交随包引擎，引擎不支持的方法转成逐条说明。新增 10 项库测试 + CLI 端到端（ZIPX 五种方法、LZH 良构/不支持方法/截断） |
| 4.4 AVIF 图片预览 | ✅ 代码完成 | 不打包 dav1d，改走系统 WIC；识别 `ftyp/avif`、HRESULT 分类文案、尺寸门先于像素缓冲、`irot` 转正；`windows` 增 `Win32_Graphics_Imaging`；12 项测试 |
| 5.1 AMSI 逐项扫描 | ✅ 代码完成 + 界面验收 | `amsi::scan_entries` 三道预算（单条 32 MiB / 总量 512 MiB / 条目数）解出每个文件条目再送 AMSI；加密、超限、解码失败记「跳过」并给原因；`skipped`/`is_complete` 阻止「全包通过」。CLI `scan --entries`、GUI「工具 → 逐项扫描包内文件（AMSI）…」；新增 14 项测试，界面结果框与 CLI `--stats` 对照一致（威胁/不可用分支仅单测覆盖） |
| 5.2 任务内密码复用 | ✅ 代码完成 | 复用机制原本已实现（`reusable`/`reuse_active` 跨越整批存活、默认不复用、最后一项不给复用勾选、取消/超限/未勾选即清零）；本轮补端到端测试 `batch_extract_reuses_one_password_for_the_whole_run` 与验收记录。GUI 正向拖入路径无法由 harness 构造（见记录第 6 节） |
| 5.3 长期密码管理器 | ✅ 评估完成（暂不实现） | 产品规则「密码不落盘」与保存密码直接冲突，属规则调整而非代码缺口；DPAPI 已实机验证（跨进程可用、entropy 绑定、错误 entropy 返回 13、膨胀约 242 字节）；给出自管文件 + DPAPI 的十条落地约束。对齐口径按「等价物或如实降级」判定已满足 |
| 6.1 自定义右键预设菜单 | ✅ 代码完成 | `src/bin/desktop/presets.rs`（8 条方案、`presets-v1.txt`、仅本机不导出）+ `src/bin/desktop/integration.rs`（`--pack-preset <编号> "%1"` 注册、卸载、残留清理）；编号在主程序二次校验，越界/损坏拒绝。实机验收欠账在阶段 0 |
| 6.2 DMG / PKG 提取 | 🔄 扩展名已登记，实机验证欠账 | `capabilities.rs`/`dropzone.rs` 已把 `.dmg`/`.pkg` 从不支持移到「能读」（实机列表/提取未验；旧记录称随包 7z 可处理部分 UDIF/PKG/XAR 变体）。按「有路径即算第一步」口径已登记；端到端样本与「仅提取，非安装」提示待补 |
| 7 性能目标收口 | 🔄 部分完成 | Python 3.12 已安装：check-formats 17/17、bench_compare 单测 18/18 通过；**三方完整矩阵已实跑（2000 文件 × 5 轮）**：解压 NewZip 2.19× Bandizip / 2.78× 7-Zip，创建 NewZip 0.97× Bandizip / 0.72× 7-Zip（目标 >3× 未达成）；解压调度基准正式跑通过。100,000 条目 SSD/HDD 矩阵、真实媒体误判率、并行 Deflate、多包全局预算、独立指标仍未开始 |
> 本方案回答一个问题：**把 NewZip 从现状推进到与 Bandizip 8.03 功能对齐，要做什么、按什么顺序做、每一步做完怎么算数。**
> 差距事实以对照文档为准，本文不重复罗列；本文负责把它们变成可排期、可验收的工作包。

---

## 一、对齐的定义与边界

**对齐口径**（Bandizip 8.03 Windows 版）：

- 官方免费功能全部有可用路径；
- 付费功能（修复 ZIP、密码管理器、恶意软件扫描、忘记密码）按"有等价或如实降级路径"处理；
- **明确不对齐**：创建 RAR（Bandizip 官方创建清单亦未列入）、8.0 停止提供的便携版和 32 位支持。

**四类范围**：

| 范围 | 处理 |
| --- | --- |
| A. 用户高频操作（拖放、解压、编辑、浏览） | 先做到日常场景无短板 |
| B. 格式覆盖（读写、分卷、转换） | 先补统一能力表，再逐项登记新格式 |
| C. 安全与修复 | 已有模块补齐缺口，付费功能做等价物 |
| D. 系统集成与自动化 | 代码已有的补实机验收，缺的补实现 |

**总原则**（继承自对照文档，全文适用）：

1. 先验收已写好的功能，再开发新功能——P2 多项缺口是"代码完成、待实机验收"。
2. 每个工作包独立交付、独立验收，能单独进入发布。
3. 不可逆操作（删除、释放、覆盖）永远保留确认和回滚。
4. 不把第三方库的能力直接算到 NewZip 名下；每个新引擎单独做格式、授权、体积和错误处理验收。

---

## 二、分阶段路线图

### 阶段 0　验收欠账清理（零新增代码，前置）

先消化"代码已有但无实机证据"的条目，避免重复开发。每项验收通过即从未完成清单移除。

| 条目 | 来源 | 验收要点 |
| --- | --- | --- |
| Explorer 右键注册/注销/UAC/便携目录迁移 | 待办 2.3 | Windows 10、11 各一次完整流程，确认只删自己写的键 |
| 偏好持久化与主题（含跨屏 DPI、明暗主题） | 待办 2.4 | 100%/150%/200% 三档切换，列显隐、视图、窗口尺寸逐项重启验证 |
| 拖入拖出实机（Explorer 双向） | 待办 2.6 | ZIP/目录/普通文件分别拖入，松手即响应；拖出到桌面保留 Zone.Identifier |
| GUI 搜索与 Ctrl+T 校验快捷键 | 待办 5.1 | 有焦点的真实窗口操作，记录搜索范围与校验结果 |
| 附加列与金属列表实机 | 待办 2.5 | 附加列显示、排序、大列表滚动截图 |
| Zone.Identifier 六条 GUI 路径像素级取证 | 待办 5.5 | 批量/智能/合并/复制/拖出/另存各留一份实机记录 |
| 修复菜单 GUI 激活复核 | 待办 3.7 | 排除驱动环境鼠标失效，人工复核菜单可点开 |
| 外部编辑器回写端到端 | 待办 2.2 | 受控样本走通 prepare→编辑→确认→写回→重新校验 |

**完成标准**：上述条目全部有实机记录或明确关闭（如人工复核确认驱动环境问题）。

**2026-12-30 补录（`--include-ignored` 全量重跑）**：默认门禁（fmt / clippy -D warnings / 16 个测试目标）全部通过。显式 `--include-ignored` 后：

- **已补齐并验证**：把 `7z.exe`/`7z.dll`/`newzip-sfx.exe` 复制到 38 个测试程序目录、设 `NEWZIP_RECLAIM_LIMITED_ROOT=.work/v10/tmp` 后，9 项环境缺失失败中的 **8 项通过**。
- **仍失败 2 项**：
  1. `native_classic_zip_split_with_password_round_trip`（`extras.rs:3909`）——**非 ASCII 密码被随包 7z 26.06 拒绝**。ASCII 密码通过；CJK/混合密码失败。NewZip 自身读回正常，是 7z 对非 ASCII 密码的兼容性边界，**不是 NewZip 产品缺陷**。测试用例用的是 `传统分卷密码-秘密`。
  2. `rar_selected_extract_matches_full_with_fixtures`（`manager.rs:428`）——`NEWZIP_RAR_FIXTURES` 指向的目录里没有真实 RAR 样本（`acceptance-fixtures/accept/` 下只有 ZIP），夹具缺失。

**非 ASCII 密码边界已写入风险清单**：创建 ZIP 时若用户输入中文/日文/韩文等非 ASCII 密码，NewZip 能正常创建并读回，但用随包 7z 引擎做「压缩后校验」或第三方 7-Zip 打开时会报密码错误。这是 7-Zip 26.06 的已知行为，不是 NewZip 的 bug。

**2026-12-30 补录（Python 3.12 就绪，阶段 7 脚本解冻）**：用户已安装 Python 3.12.10（`%LOCALAPPDATA%\Programs\Python\Python312\python.exe`，需全路径 + `-I` 调用，`python`/`python3` 占位程序不在 PATH）。三项结果：
- `tests/test_bench_compare.py`：18 项单测全部通过。
- `scripts/check-formats.py`：**17/17 通过**（11 个预期拒绝、2 个 RAR 夹具跳过不变）。首轮唯一不符是 TGZ 行——脚本仍按旧「还原单个 sample.tar」预期比对，而阶段 4.1 起 `.tgz` 内层为有效 TAR 时直接列举/释放内层条目（不留中间 tar），属脚本预期滞后而非产品回退；已把脚本 TGZ 分支改为按内层 TAR 条目（4 文件 + 目录）比对后全绿。
- `scripts/bench_compare.py` 冒烟（200 文件 × 1 轮）：Bandizip CLI 本机未安装（PATH 与注册表均无，如实 unavailable）；NewZip 解压 2.33× 7-Zip、创建 0.97× 7-Zip。
- **三方完整矩阵已实跑（2000 文件 × 5 轮）**：Bandizip CLI 由用户提供于 `D:\Tool\bandizip\bc64.exe`（Build 27175；按"安装到 D:\Tool\bindzip cli"的要求验证目标为空后即放弃复制——移动文件即移动 Bandizip 自身，且 bc64 依赖同目录 Ark*.dll，复制单文件不可运行）。解压：NewZip 0.393s vs Bandizip 0.860s（**2.19×**）、vs 7-Zip 1.094s（**2.78×**）；创建：NewZip 0.260s vs Bandizip 0.252s（0.97×）、vs 7-Zip 0.188s（0.72×）。三方解压均 >2× 但未达 >3× 目标；创建仍慢于两者。报告在 `target/bench-compare-3way/`（不入库）。
- `scripts/bench_extract_schedule.py` 冒烟（8 MiB × 1 轮）通过：deflate-skew 4+balanced 1.455x、small-files-2000 4+count 1.828x，解压结果 SHA-256 全部一致。完整 32 MiB × 3 轮正式跑已通过（deflate-skew 4+balanced 1.474x、small-files-2000 4 线程 1.920x、store-large 持平）。逐项记录见 [verification/阶段7脚本解冻-2026-12-30.md](../verification/阶段7脚本解冻-2026-12-30.md)。

### 阶段 1　格式能力表与创建补全（1–2 个迭代）

把分散在各处的格式判断收敛成一份共享表，再补创建侧的缺口。

#### 1.1 共享格式能力表（新模块 `src/capabilities.rs`）

现状：能力判断散落在 `lib.rs` 的 `extract_with_password`、`create.rs`、`edit.rs`、`extras.rs`、`dropzone.rs` 各处，用户在不同入口看到不一致的选项。

做法：

- 一张表登记每种格式的 **读/写/编辑/分卷/加密/AMSI 适用范围**；
- GUI 各入口（创建、解压、编辑、修复、扫描）和命令行都查同一张表；
- 组合不支持时在开始前指出原因，不静默降级。

验收：高级 ZIP、加密 7Z、传统 ZIP 分卷逐项验证；同一入口下不可用的选项不显示或如实标注。

#### 1.2 GUI 分卷 ZIP 加密（待办 3.5 缺口一）

现状：`extras.rs` 调 `create_zip_split` / `create_zip_classic` 时密码写死 `None`，对话框无密码控件；底层命令行已支持 `create --split <MiB> --password-stdin`。

做法：对话框增加密码控件，把已存在的底层能力接到界面上。

验收：界面创建加密分卷，命令行可解开；错密、取消不留半成品。

#### 1.3 原生 ZIP 压缩级别选项（待办 3.5 缺口二）

现状：`create.rs` 一律用 `SimpleFileOptions::default()`（默认等级 6），CLI 无 `--level`，GUI 无级别控件；7z 路径已有三级。

做法：CLI 加 `--level 0..9`，GUI 加级别控件，7z 与 ZIP 路径共用同一组默认。

验收：各级别输出可被对照工具解开；0/9 级耗时与体积差异符合预期。

#### 1.4 ZIP 创建加入修改时间与外部属性保留

现状：创建路径未保留条目修改时间， Bandizip 对齐场景（备份、归档）需要。

做法：`create.rs` 写入条目 mtime、外部属性。

验收：解出后 mtime 与源文件一致（误差 ≤2 秒）；对照工具可读到正确时间。

### 阶段 2　高频解压体验（1–2 个迭代）

#### 2.1 解压选中项等三条路径补齐 Zone.Identifier（待办 5.5 缺口四）

现状：「全部解压」带标记，「解压选中项」「解压到同级新文件夹」「解压到桌面新文件夹」不带，同一界面行为不一致。

做法：`actions.rs` 的 `Kind::Extract` 成功回调补 `propagate_zone_files`。

验收：三条路径解出的文件都带 ZoneId=3；已有标记不被覆盖。

#### 2.2 自解压包前缀程序传播 Zone.Identifier（待办 5.5 缺口五）

现状：`newzip-sfx.rs` 调 `newzip::extract` 后无 zone 调用。

做法：前缀程序解压完成后调 `propagate_zone`。

验收：浏览器下载的自解压包双击解出后，文件仍带"来自互联网"提示。

#### 2.3 外部编辑临时文件与修复产出补 Zone.Identifier（待办 5.5 缺口一、二）

做法：`external.rs` 的 `prepare` 写临时文件后补 zone；`repair.rs` 新包落盘后补 zone。

验收：三条遗留路径全部对齐。

#### 2.4 分卷合并临时空间预检与取消（待办 3.2 缺口）

现状：`other.rs` 的 `with_merged` 用系统默认临时目录，不在目标盘、可能跨卷，无 `GetDiskFreeSpaceExW` 预检；`merge_volumes` 无 cancel 标志。

做法：合并前查询目标盘可用空间并预检，加取消标志。

验收：空间不足时开始前拒绝；合并中可取消，取消后无残留。

#### 2.5 嵌套压缩包只读浏览（对照 §4 编辑表）

现状：多层包没有统一返回路径，用户要反复手动解压内层。

做法：包内双击另一个压缩包时，以只读方式在临时层打开，返回时恢复上层选中项；深度、字节、时间预算超限即停止。

验收：三层嵌套（ZIP 套 7Z 套 ZIP）逐层进出；每层临时副本隔离；达到预算即拒绝并提示。

**已实现（2026-12-29）**：

- 新建 [`src/nested.rs`](../src/nested.rs)，`NestedFrame` 表示当前层，`open` 把内层条目读进受限内存缓冲后写入 `.newzip-nested-` 临时目录，返回下一层帧；三道预算（`MAX_DEPTH = 8`、`MAX_BYTES = 64 MiB`、`MAX_TIME = 30 秒`）超限即拒绝，拒绝文案直接面向用户。
- GUI 双击受支持归档条目时走 `OpenRoute::Nested`：后台线程执行 `nested::open` + `nested::list`，成功压入 `nested_stack`（保存上层条目快照），失败原层不动；返回时 `up_nested` 弹栈并恢复上层列表，不重新读盘。
- 临时副本只读、隔离，进程退出由操作系统回收；密码只保存在内存 `Zeroizing` 里，不写盘、不进日志。
- 库测试 7 项覆盖：根帧、单层打开、三层往返、深度预算、非归档条目、索引越界/目录条目、超字节预算。
- 遗留缺口：返回时恢复**上层选中项**（当前只恢复条目列表，不恢复具体选中状态）；Bandizip 的面包屑导航未实现；临时副本在进程退出前不主动清理。
- 验收记录见 [verification/嵌套浏览-2026-12-29.md](../verification/嵌套浏览-2026-12-29.md)。

### 阶段 3　编辑与回写可靠性（1 个迭代）

#### 3.1 外部编辑器「保存回压缩包」显式化（对照 §4 编辑表）

现状：回写靠外部编辑器退出后 `poll` 检测，用户不知道"什么时候算改完"。

做法：编辑会话窗口提供明确的「保存回压缩包」按钮；原包已变化时只允许另存副本。

验收：原包被另一程序替换、编辑器提前退出、保存失败三种情况都能找回修改，且不静默覆盖。

**✅ 代码完成（2026-12-29）**

- `src/bin/desktop/external.rs`：
  - 编辑器运行期间新增「检查变化」按钮，显式调用 `inspect_running()` 只做预览，绝不写回。
  - 检测到变化后，同一面板给出「确认写回压缩包」或「放弃修改」；写回仍走原有 `replace_external` + `recheck` 双确认路径。
  - 原包在编辑期间被替换时，面板显示红色提示并只给「另存为副本…」出口；调用 `save_copy_beside` 写入原包旁的 `.edited.zip`（或带序号），绝不覆盖原包或已有副本。
  - 新增 3 项测试：原包被替换后另存副本找回修改、另存副本不覆盖已有副本、显式检查只做预览不写回。
- 遗留缺口：另存副本路径由程序自动生成（`原包名.edited.zip`），未弹出保存对话框让用户指定位置；实机验收（编辑器运行中显式检查、原包被替换、编辑器提前退出）尚未补。

#### 3.2 包内编辑前备份提示（对照 §4 编辑表）

现状：已有临时重写与 `.bak`，但首次覆盖前不显示备份位置。

做法：首次覆盖前弹一次提示，显示 `.bak` 位置；提供"不再提示"选项。

验收：模拟程序中断，能从备份位置找回原件。

**✅ 代码完成（2026-12-29）**

- `src/bin/desktop/options.rs`：新增持久化布尔 `backup_prompt`（默认 `true`）。与 `diagnostics`/`experimental` 同属**仅本机**键：`options-v1.txt` 本地往返保留，导出文件不含，导入时即使出现也忽略（`settings::keep_private` 按本地值补回），外来配置无法静默关掉备份提示。
- `src/bin/desktop/actions.rs`：
  - 新增 `BackupNotice`（`archive`/`backup`/`label`/`never`/`error`/`resume`）与 `Resume::{Plain, Guarded}`；`Prompt` 增加 `notice` 与 `notice_shown`（本次运行最多提示一次），`active()` 同时覆盖对话框与提示，模态门控与 Esc 处理沿用原有语义。
  - `App::begin_change` / `App::begin_guarded_change` 成为所有写回入口：对话框确认、粘贴、拖入追加、文本编辑替换、外部编辑写回都经此判断；需要提示时只登记 `BackupNotice`，不改包、不建备份。
  - `App::backup_notice_ui` 绘制提示：标题「即将<动作>」、说明「修改失败时原包保持不变」、**将创建的 `.bak` 绝对路径**、「已存在会自动改用带序号名称」、勾选框「不再提示备份位置」、取消/「继续并备份」；Enter 确认、Esc 取消。
  - 勾选「不再提示」时调 `persist_backup_prompt_off`：先写盘、成功才改内存；写盘失败在提示框里红字说明并保持提示开启，本次修改仍可继续，绝不出现「这轮关了、下次又开」。
  - 取消时普通编辑什么都不做；外部编辑写回取消时 `temp.keep()` 保留临时目录并报出路径，不静默丢弃用户刚改好的内容。
- 测试（4 项，均通过）：
  - `backup_notice_gate_shows_once_and_honours_the_setting`：默认提示、本次运行只提示一次、用户关闭后不再提示；
  - `unchecking_the_notice_persists_only_after_a_successful_save`：写盘失败保持开启、成功才同步内存；
  - `backup_notice_confirms_before_touching_the_archive`：提示期间原包字节不变、无备份；Esc 取消不启动任务且状态栏说明未改动；再次确认后 `.bak` 与修改前原包逐字节一致、新条目真的写入、`notice_shown` 置位；
  - `interrupted_edit_is_recoverable_from_the_backup_location`（验收要点）：备份后把原包写坏模拟中断，`newzip::list` 对原包报错，而 `.bak` 仍可列出条目、内容与原件一致。
- 设置中心「安全与隐私」新增开关「修改压缩包前显示备份位置」，搜索别名「备份 / bak / 提示」。
- 遗留缺口：提示演示的实机截图未补；`.bak` 只保留最近一次（名称自动避让，不会覆盖），没有按时间清理旧备份的策略。

#### 3.3 ZIP 编辑扩展到加密条目（对照 §4 编辑表）

现状：含加密条目的包整体拒绝编辑。

做法：密码已在内存时，允许对未加密条目做增删改名，加密条目保持只读。

验收：混合包只改未加密条目；加密条目内容、密码不落盘。

**✅ 代码完成（2026-12-29）**

实现比原案更省事也更安全：**整条编辑链路完全不用密码**。`edit.rs` 对未改动条目一律
`raw_copy_file` 原样搬运，加密条目的密文、加密标志、AES 校验值、data descriptor 都
逐字节保留，因此既不需要解密，也就没有任何密码被读入内存或落盘（原先「密码已在内存时
放行」的前提只适用于读取，编辑侧直接绕开了它）。

- `src/edit.rs`
  - `preflight` 不再整包拒绝加密条目：改为逐条记 `SourceEntry.encrypted`；未加密条目仍限
    Stored/Deflated，加密条目的压缩方法来自 AES extra field，不做白名单判断；未加密目录
    依旧不允许声明数据，加密目录条目放行。
  - `plan_delete` / `plan_rename` / `plan_replace` 拒绝对加密条目（或含加密后代的目录）
    的删除、改名、替换，报错统一含「加密条目只读」；`entry_is_encrypted` 负责连同后代判断。
  - 新增 `edit::read_only_entries(&[Entry], &[bool]) -> Vec<bool>`，规则与写盘一致，供界面
    在弹确认框之前预检。
- `src/lib.rs`：新增 `zip_encryption_flags(&Path) -> Result<Vec<bool>>`，只读中央目录、
  不解压；顺序与 `list` 一致。
- `src/bin/desktop/actions.rs`：新增 `read_only_entries` / `is_read_only` / `guard_read_only`；
  删除、改名在弹确认框前就拒绝，替换（文本编辑、外部编辑保存）在启动任务前拒绝；
  `commit_dialog` 对删/改名再做一次兜底校验。**改注释不对条目做任何改动，混合包照常允许**
  （原计划未限制，实测 `set_raw_comment` 与条目复制互不影响）。
- `src/bin/desktop/more.rs`：文本编辑只拒绝「所选条目加密」，不再拒绝整个混合包。
- `src/bin/desktop/external.rs`：外部编辑同理，只拒绝加密条目本身。
- 帮助文本与 `docs/功能说明.md` 同步说明「加密条目只读」。

测试（全部离线）：`edit.rs` 新增 3 项（混合包增删改未加密条目且密文字节/索引/明文不变；
加密条目删改名替换四项拒绝且原包字节不变；含加密后代的目录只读、同级未加密文件仍可替换），
GUI 新增 1 项（确认框不弹、任务不启动、只删未加密条目、加密条目仍可用原口令读出），
外部编辑新增 1 项（混合包可打开未加密条目、拒绝加密条目）。

遗留缺口：加密条目暂不能原地改内容（需先解除加密或新建包）；含 ZipCrypto（传统加密）
的条目沿用同一只读路径，只验证了 AES 样本；未做实机截图。

### 阶段 4　格式转换与组合格式（1–2 个迭代）

#### 4.1 TGZ 一步解压（对照 §4 格式表）

现状：`.tgz` 要先得到 TAR 再打开，用户多一步。

做法：识别 `.tgz`/`.tbz`/`.txz` 后缀后，流式解码交给 TAR 读取器，计入两层总量，完成后不留中间 TAR。

验收：嵌套目录、空文件、中文、损坏内层、空间不足样本全部通过；失败保留源包。

**完成情况（2026-12-29）**

- `src/tarstream.rs`：内层 TAR 逐块读取器。校验 512 字节头块的标准校验和、八进制/base-256 大小、数据区 512 对齐、全零终止块之后只允许零填充；支持 ustar `prefix`、GNU `L`/`K` 长名字、PAX `x`/`g`（只采纳 `path`/`size`/`linkpath`）。条目数 100 万、头块数 1000 万、总量 512 GiB、扩展头 1 MiB 的上限与 `seven` 一致。
- `src/seven/solid.rs`：外层用进程内解码器（gzip → `flate2::MultiGzDecoder`，bzip2 → `bzip2::MultiBzDecoder`，xz → `lzma_rust2::XzReader`，都支持多成员流），内层交给 `tarstream`；条目统一走 `seven::validate_entries`，路径安全、大小写/重名、文件目录冲突、链接与设备拒绝的文案与普通 `.tar` 相同。解压两遍流：第一遍预检并统计空间，第二遍写入临时目录，`rename` 发布；失败、取消、空间不足都不发布目标且源包不改动。
- `src/other.rs`：`.tgz/.tbz/.tbz2/.txz/.tar.gz/.tar.bz2/.tar.xz` 先只读内层首块，是 TAR 就走一步解压（`list`/`test`/`stream`/`extract`/`selected` 五条入口全部分派）；内层不是 TAR（如误命名的裸 `.gz`）仍按原单流路径打开，不把能打开的文件变成打不开。
- `src/seven.rs`：7-Zip 对损坏 TAR 与空 TAR 打印的内容完全相同，因此 `Type = tar` 且无条目时按字节调用 `tarstream::validate` 复核，并把 `tar` 从"缺 `Blocks` 也算空归档"的白名单中移出。
- `Cargo.toml` 显式声明 `bzip2 0.6.1` 与 `lzma-rust2 0.26.1`（此前仅经 `zip` 传递引入）。

已知边界：`.tar.gz` / `.tar.bz2` / `.tar.xz` 这类双段后缀在本轮一并纳入一步解压（`StreamKind::from_path` 按 `.tar` 词干识别），内层不是 TAR 时仍退回单流且解出名字不会叠成 `.tar.tar`；传统 `.tgz` 内层若含 GNU 稀疏文件（`S`）仍按不支持类型拒绝。验收记录见 [TGZ一步解压-2026-12-29](../verification/TGZ一步解压-2026-12-29.md)。

#### 4.2 RAR / 7Z 转 ZIP（对照 §4 格式表）

做法：已打开包的菜单加「另存为 ZIP」；读取到隔离目录，按规则创建临时 ZIP，重新打开核对后发布；保留源包，列出可能丢失的注释、权限、加密属性。

验收：加密 RAR 转 ZIP 前先询问输出是否加密；转换失败不发布新包；对照工具能解开。

**完成情况（2026-12-29）**

- `src/convert.rs`：`convertible_source` 只读文件头判定源包（普通 ZIP 与自解压容器拒绝，符号链接/目录/缺失拒绝）；`convert_to_zip` 走"解出隔离目录 → 重建临时 ZIP → 重新打开核对名称集合与字节数 → 不覆盖发布"，容量预检按"解出副本 + 输出 ZIP"的最坏合计，取消与失败都删除临时目录。`ConversionReport` 逐条列出会丢失/改变的属性（注释、UNIX 权限、外部属性、固实块、压缩算法、多卷合并、加密状态）。
- CLI `newzip convert 源包 输出.zip [--encrypt] [--level] [--stats] [--password-stdin]`；界面「文件 → 另存为 ZIP…」，源包已加密时确认框提供密码与「用同一密码加密新 ZIP」勾选（默认不勾选），嵌套层与普通 ZIP 拒绝。
- 验收记录见 [另存为ZIP-2026-12-29](../verification/另存为ZIP-2026-12-29.md)。

已知边界：本机无 RAR 创建器，加密 RAR 的确认流程用加密 7z 实机验证，加密 RAR 读取复用既有 `seven` 密码路径；传统 ZIP 分卷源包会先合并再转换，未做独立实机矩阵；转换必然重编码，需要逐字节保留时请复制原包。

#### 4.3 ZIPX / LZH 只读（对照 §4 格式表）

做法：先只读，按压缩方法准备样本；缺少解码器时指出具体方法。

验收：能列出即算第一步通过；不能承诺完整 ZIPX 写。

**完成情况（2026-12-29）**

- ZIPX 不是独立容器：`zip` crate 补开 `deflate64`/`xz`/`ppmd`/`zstd` 后，Deflate64、BZIP2、LZMA、XZ、Zstd、PPMd 条目都能列、能校验、能解压（用随包 7z 26.06 生成样本，五种方法解出字节与源文件逐一同）。
- 新增 [`src/zipx.rs`](../src/zipx.rs)：按方法的 APPNOTE 编号对照名称，能解码的沿用 `zip` 调试名（`Deflated`、`Bzip2`…），缺解码器的显示「Shrink（不支持）」这类标签；预检在**任何写盘之前**拒绝，错误写明编号、名称、条目与「可能来自 ZIPX 或旧式 ZIP」的下一步。方法 1（Shrink）用自建最小 ZIP 实机确认目标目录不创建。
- LZH：随包 7z 26.06 按文件头「偏移 2 的 `-` + 偏移 3 的小写 `l` + 偏移 6 的 `-`」识别（实测 `-lh5-`/`-lz5-`/`-lhd-`/`-l00-` 命中，`-LZ5-`/`-lh0x` 不命中），[`lib.rs`](../src/lib.rs) 的 `head_is_lzh` 用同一规则，在 `PK` 判断之前路由到引擎。`seven.rs` 接受 `Type = Lzh`，头部 `ERRORS:`/`WARNINGS:` 块不再被当成「格式有歧义」：`ERRORS:` 带原因拒绝（截断样本报 `Unexpected end of archive`），`WARNINGS:` 放行，尾部 `Warnings: 1`/`Errors: 1` 汇总行跳过。
- LZH 的 `CRC` 是 16 位 CRC-16（7-Zip 补零成 8 位打印），不能当 CRC32 用。[`CheckedEntry`](../src/seven.rs) 增加 `crc_is_crc32`：LZH 条目改由引擎自己核对校验和（`7z t`/`x -so` 在数据错误时返回非零），其它容器仍逐条本地 CRC32。整包流式提取因此不再对 LZH 误报「CRC32 不匹配」。
- 引擎报 `Unsupported Method` 时（如 `-lz5-`），单条流式/整包/校验三条路径都换成「随包 7z 引擎不支持条目 … 的压缩方法 …，已跳过且未写出任何数据」；`7z t` 的诊断只带条目名，按列表里记录的方法串找回。CRC、密码、数据错误不会被误判成方法问题。
- GUI / CLI 扩展名：`zipx`/`lzh`/`lha` 从「不支持」移到「能读」，落地在 `capabilities.rs`、`dropzone.rs`、`landing.rs`、`newzip-gui.rs`、`browser.rs`。
- 验收记录见 [ZIPX与LZH只读-2026-12-29](../verification/ZIPX与LZH只读-2026-12-29.md)。

已知边界：没有 ZIPX 写出（压缩方法仍由创建面板的 Deflate/Stored 等常规选项决定）；`-lh1-`/`-lh2-`/`-lh3-`/`-lh8-`/`-lz5-`/`-lh9-`/`-pm2-` 等引擎不支持的方法只能列出、不能解压；LZH level-1/2 头在随包 7z 中同样打不开（引擎只认 level-0），本机样本验证未通过，如实记为不支持。

#### 4.4 AVIF 图片预览（对照 §6 新版变化）

现状：`Cargo.toml` 图片依赖启用 PNG/JPEG/WebP/BMP/GIF/TIFF。

做法：评估解码组件与发布体积，再决定是否启用。

验收：旋转、透明、超大图、损坏图均有明确行为。

**完成情况（2026-12-29）**

- 结论：不把 AV1 解码器打进安装包。`image` 0.25 的 AVIF 解码需要 dav1d（`avif-native`）或 ravif/rgb（`avif`），两者都不在离线缓存里，`cargo add --offline` 无法解析；而且会给发布件加一个不小的原生依赖。改用系统 Windows Imaging Component：调用 `IWICImagingFactory` 的 `CreateDecoderFromStream → GetFrame → CreateFormatConverter(32bppRGBA) → CopyPixels`，解码器来自系统已装的「AV1 视频扩展」或「HEIF 图像扩展」。
- 新增 [`src/bin/desktop/wic.rs`](../src/bin/desktop/wic.rs)：`is_avif` 按 `ftyp` 盒里的 `avif`/`avis` 品牌识别（`isom`/`mp42`/`heic`/`mif1` 不误判），`decode` 在 `CopyPixels` 之前调用查看器的尺寸门（单边 16,384 / 总像素 4,000 万），`ComGuard` 配对 `CoInitializeEx`/`CoUninitialize`，`RPC_E_CHANGED_MODE` 视为可用，避免在已初始化的线程上失败。
- 错误文案按 HRESULT 分类：`WINCODEC_ERR_COMPONENTNOTFOUND` → 「系统未安装 AVIF 解码器（需要「AV1 视频扩展」或「HEIF 图像扩展」）」；`WINCODEC_ERR_BADIMAGE` → 数据损坏；`WINCODEC_ERR_UNSUPPORTEDPIXELFORMAT` → 像素格式不支持；其余保留 HRESULT。这正是名单里说的「缺少解码器时指出具体方法」，只是落在图片而非压缩方法上。
- 查看器接入：`viewer::supports` 增加 `avif`，`decode_image` 先判 AVIF 再走 WIC，其余格式仍走 `image`；`browser::file_kind` 把 `avif` 归到图片配色。
- 依赖：`windows` 增加 `Win32_Graphics_Imaging`（只多一个特性，`Win32_System_Com` 原本已开）。
- 测试 10 项（`wic`）+ 2 项（`viewer`）：品牌识别与误判边界、HRESULT 文案、损坏 AVIF 不 panic、尺寸门先于像素缓冲、真实 480×256/4K 样本解码、`irot` 90° 样本按转正后的 1080×1920 输出、转换器保留半透明 alpha。真实样本放在构建目录 `target/probe-avif/`（`AOMediaCodec/av1-avif`、`AOMediaCodec/libavif` 公开测试图），不入库；样本缺失时测试跳过，离线门禁不依赖外网。
- 验收记录见 [AVIF预览-2026-12-29](../verification/AVIF预览-2026-12-29.md)。

已知边界：AVIF 解码完全依赖系统组件，未安装扩展的机器只能看到明确错误（如实降级，与 Bandizip 自带的 dav1d 不同）；动画 AVIF（`avis`）只显示首帧；10-bit / HDR 由系统解码器转成 8-bit RGBA，不做色调映射；HEIC/HEIF 不在此阶段范围（同为系统扩展，可后续按同一路径放开）；32 位 ARM 及其它平台走 `not(windows)` 桩，返回「当前平台不支持 AVIF 预览」。

### 阶段 5　安全能力补全（1 个迭代）

#### 5.1 AMSI 逐项扫描（对照 §4 安全表，Bandizip 付费等价物）

现状：只扫归档文件本身，不解压内容。

做法：受限解码 + AMSI 对接；解码总量设上限；显示已扫、跳过、不可用数量；扫描未完成不显示"全包通过"。

验收：正常样本、超限条目、加密条目、扫描服务不可用四种场景计数与清单一致。

**完成情况（2026-12-29）**

- 结论：不解压到磁盘。`amsi::scan_entries` 逐条 `read_entry` 到内存（有界 writer，超限即失败），送 `AmsiScanBuffer`，全程不写临时文件、不执行任何内容。与已有的 `scan_file`（只看归档原始字节）并列，而不是替换它——两者发现的样本不同，界面上也分两个菜单项。
- 三道预算同时生效：(1) 单条上限 `DEFAULT_ENTRY_MAX_BYTES` = 32 MiB，超过直接跳过、**不读入内存**；(2) 本次总量 512 MiB，触顶后其余条目全部记为跳过并写明原因；(3) 条目数 10 万。任何一个触顶都让 `is_complete()` 为假。
- 五类结局互不合并：`Clean`（未检出）/ `Threat`（发现威胁，带判定码与偏移）/ `Unavailable`（本机没有可用 AMSI）/ `Skipped`（加密、超限、解码失败、触顶，逐条带原因）/ 未扫描（调用方自行显示）。`EntryScanReport` 的 `clean/threats/unavailable/skipped` 四个计数按结局划分，恒等于条目数。
- 界面：`actions.rs::entry_scan_dialog` 的标题只有四种可能——「发现威胁（N 项）」「不可用（N 项）」「未检出」「未完整（N 项未送检）」，**有跳过项时永远不会显示「未检出」**；正文只列未检出以外的条目（最多 20 行），并附「不能据此认为整包干净」。
- 命令行：`newzip scan <包> --entries [--entry-max <MiB>] [--entry-total <MiB>] [--password-stdin] [--stats]`；每个条目一行 `状态<TAB>大小<TAB>名称[<TAB>原因]`，再跟汇总；`--stats` 输出 `mode=scan-entries` 的单行 JSON（`items/clean/threats/unavailable/skipped/complete`）。发现威胁退出码 2；有跳过项不影响退出码（跳过不是错误）。
- 密码：只经 `--password-stdin` 或界面内存传入，`Zeroizing` 持有，任务结束即清零；不加密码时加密条目记「跳过」而不是「未检出」。
- 测试 14 项：库 6 项（计数划分、加密条目跳过、单条超限不读、总量触顶、条目数触顶、只有目录的包）+ 界面 3 项（威胁/未完整/完全干净三种标题）+ CLI 4 项（`--entries` 端到端、总量触顶、完全干净、加密条目跳过）+ `main` 1 项（默认值与参数边界）。

已知边界：解出的是**条目原始字节**，不递归扫描嵌套压缩包内部（嵌套层需逐层打开再扫）；固实 7z/RAR 每条都要重解上游数据，性能由引擎决定，本轮只用小样本；威胁分支与「不可用」的**界面渲染**仍未实测（本机 Defender 会在样本落盘前拦下，与 `scan_file` 的既有欠账相同）；未在缺 `amsi.dll` 的机器上实测「不可用」。界面实测见 [AMSI逐项扫描-2026-12-29](../verification/AMSI逐项扫描-2026-12-29.md)：正常样本结果框读数与 CLI `--stats` 一致，「完成」按钮的点击区域未标定，关闭用 Escape。

#### 5.2 任务内密码复用（对照 §4 安全表，密码管理器前置）

现状：项目规则要求密码不落盘，批量解密多个包时要反复输入。

做法：本次任务内主动复用，结束清除；不随设置导出。

验收：同批多个加密 ZIP 只输一次密码；任务结束后内存清零；重启程序无残留。

**完成情况（2026-12-29）**

- 结论：机制已存在，本轮补齐回归测试与验收。批量解压的 `reusable: Option<Zeroizing<String>>` 与 `reuse_active` 在 `run_task` 里跨越整批存活，逐项传给 `run_with_password`；密码始终是 `Zeroizing<String>`，离开作用域即清零，不写设置、不进日志、不进命令行。
- 默认**不**复用：密码框里的「对本批其余加密 ZIP 使用此密码」未勾选时，下一个加密包照常询问。最后一项的 `can_reuse` 恒为假，因此不会把密码留给不存在的下一项。
- 保留/清空规则区分四类结局：成功且勾选 → 归还共享密码；与密码无关的失败（损坏、权限）或用户在提示框选「跳过此项」且密码来自共享 → 保留，不连累后面的包；**取消**（任务取消或「取消剩余」）、超出 `MAX_PASSWORD_TRIES`（6）、未勾选 → 立即清空 `reusable`/`reuse_active`。
- 新增端到端测试 `batch_extract_reuses_one_password_for_the_whole_run`：两个 AES-256 ZIP，后台跑 `run_task(Task::Extract …)`，断言整批只收到一次 `NeedPassword`（`prompts == 1`、`index == 0`、`can_reuse == true`），两个输出目录内容分别正确，无失败、无跳过。
- 既有两项界面单测继续覆盖「默认不勾选」与「`can_reuse` 为假时忽略复用勾选」。
- 未验证：GUI 批量拖入的正向路径无法由 harness 构造（`route_args` 只接受一个绝对路径；winit 用 OLE `RegisterDragDrop` 而非 `WM_DROPFILES`；密码框无 Enter 处理），详见验收记录。加密 7z/RAR 的复用依赖引擎错误文本，本轮样本仅 ZIP。
- 验收记录：[任务内密码复用-2026-12-29](../verification/任务内密码复用-2026-12-29.md)。

#### 5.3 长期密码管理器（可选，依赖产品规则调整）

若产品规则允许：评估 Windows DPAPI，独立开关，不随设置导出。

**评估结论（2026-12-29）：暂不实现，当前状态已满足对齐口径。**

- 阻塞点是产品规则，不是技术：`README.md:123`、`docs/功能说明.md:458`、`docs/设置中心规划.md:58` 三处对外承诺「密码不落盘」，而 `Options` 本身没有密码字段、导出函数也排除一切路径与凭据。加密码库等于改写一条对外承诺，必须先由产品决定。
- 技术侧已实测（Windows 11 26200）：DPAPI `CryptProtectData` 可在同一用户的不同进程间解开（防拷走，不防同机同用户）、entropy 逐字节绑定（错误 entropy 返回 13）、密文固定膨胀约 242 字节；`CredWriteW` 单条上限 2560 字节，`CredDeleteW` 对不存在条目返回 1168，可做幂等删除。
- 若将来放行，推荐自管文件 + DPAPI：`%LOCALAPPDATA%\NewZip\vault-v1.bin`，当前用户 scope + 固定 entropy，独立开关默认关闭，不随设置导出，导入无法创建或覆盖，逐条与整体删除都要确认，条目数/单条大小/文件大小都要有上限，明文只在 `Zeroizing` 内存里。完整十条约束与测试要求写在验收文档里。
- 对齐口径：Bandizip 的密码管理器是付费功能，按方案第 40 行允许「等价物或如实降级」。任务内复用（5.2）+ 密码只存内存 + 提示框明确说明「不写入磁盘」，已构成等价路径与如实降级，因此不实现密码库不影响「对齐完成」的判定。保持「密码不落盘」反而是 NewZip 相对 Bandizip 的差异点。
- 已知风险：任何保存密码都会把攻击面从内存扩大到磁盘 + DPAPI master key；同机同用户的恶意程序仍可解开，任何面向用户的说明都不得暗示「加密保存 = 安全」。
- 评估记录：[长期密码管理器评估-2026-12-29](../verification/长期密码管理器评估-2026-12-29.md)。

### 阶段 6　系统集成收尾（1 个迭代）

#### 6.1 自定义右键预设菜单（对照 §6 新版变化）

做法：用户命名一组设置（如"发邮件用 ZIP"），菜单只传方案编号，主程序校验；禁止任意命令文本。

验收：Windows 11 新式菜单与传统菜单各验一次；方案编号与主程序设置一致。

**完成情况（2026-12-30 复核）**

- `src/bin/desktop/presets.rs`：最多 8 条命名预设，字段与 `options::Options` 的创建子集一一对应；独立文件 `presets-v1.txt`（16 KiB 上限），保存失败/文件损坏回空列表；**不保存密码**；`Editor` 草稿与磁盘分离，保存成功后才可能被右键菜单使用。
- `src/bin/desktop/integration.rs`：注册表只写 `--pack-preset <编号> "%1"`，编号 1–8 在主程序二次校验；菜单文字去控制字符并截断 40 字符；卸载计划逐个核对 `command` 指向本 exe 后才删除；`remove_stale_preset_verbs` 清理本次不再登记的旧编号。
- `src/bin/newzip-gui.rs`：`Startup::PackPreset(number, path)` 三段式严格解析，编号越界/文件缺失/损坏只报错不压缩。
- 遗留：实机注册/注销/新式菜单验收欠账在阶段 0。

#### 6.2 DMG / PKG 提取（对照 §6 新版变化）

做法：先目录列表和普通文件提取；不解出的文件当作可在 Windows 安装。

验收：公开样本列表、提取、校验通过；明确提示"仅提取，非安装"。

**完成情况（2026-12-30 复核）**

- 扩展名登记：`.dmg` / `.pkg` 已加入 `capabilities.rs::READ_EXTENSIONS` 与 `dropzone.rs::SUPPORTED_ARCHIVES`，从不支持列表移除；拖入与打开对话框现在按「能读」路由。
- 实机验证欠账：端到端列表/提取/校验未跑；「仅提取，非安装」的面向用户提示未补；公开样本矩阵未建立。
- 已知边界：随包 7z 对 UDIF DMG（udco/udzo/udxx）与 PKG/XAR 有历史支持记录，但变体多、无本地样本，不保证全部可读；本阶段按「有路径即算第一步」登记，不承诺完整支持。自建 `koly`/`xar!` 签名样本已确认 7z 会按 Dmg/Xar 识别并明确报「Cannot open the file as [Dmg]/[Xar] archive」，说明错误路径走通；真实可用样本仍需公开来源。

### 阶段 7　性能目标收口（独立迭代，与前六阶段并行）

性能目标（吞吐 >3× Bandizip 与 7-Zip）未达成，单独收口：

| 条目 | 来源 | 要点 |
| --- | --- | --- |
| 三方大样本矩阵 | 待办 4.1 / 4.2 | 同一命令重复生成 NewZip/Bandizip/7-Zip 压缩与解压矩阵；失败轮次不参与统计；Python 3.12 已装（全路径 `-I` 调用），`check-formats.py` 17/17、`test_bench_compare.py` 18/18 通过；**三方矩阵已实跑（2026-12-30，2000 文件 × 5 轮）**：解压 NewZip 2.19× Bandizip / 2.78× 7-Zip（>2× 但 <3×），创建 NewZip 0.97× Bandizip / 0.72× 7-Zip（慢于两者）；Bandizip CLI 用用户提供的 `D:\Tool\bandizip\bc64.exe`（Build 27175） |
| 100,000 条目 SSD/HDD 矩阵 | 待办 4.2 | 列表滚动与搜索不阻塞；内存峰值有上限断言。UI 层已用 `egui ScrollArea::show_rows` 虚拟化（`browser.rs`），但缺 10 万条目实机矩阵与峰值断言 |
| 智能压缩真实媒体误判率 | 待办 4.3 | 真实 JPG/MP4/MP3 样本，不是自建随机数据；Python 3.12 已装，样本生成与误判统计脚本实跑未开始 |
| 单超大文件并行 Deflate | 待办 4.4 | 大于 256 KiB 的分块 Deflate，输出字节一致；Python 3.12 已装，验证脚本实跑未开始；**并行 Deflate 代码本身未实现** |
| 多包全局线程预算 | 待办 4.4 | 批量循环不再串行 for，包间并行与包内并行共享预算；现有 `Options.memory_mib` 已按每路 32 MiB 收窄 ZIP 并发（`jobs.rs::zip_jobs_with_budget`），全局共享预算未实现；解压调度基准脚本 `bench_extract_schedule.py` 已可运行（2026-12-30 正式跑 32 MiB × 3 轮：deflate-skew 4+balanced 1.474x、small-files-2000 4 线程 1.920x、store-large 持平，结果哈希全部一致） |
| 启动/空闲内存/安装包体积独立指标 | 待办 4.4 | 不与吞吐量混为一个分数 |

---

## 三、技术方案要点

### 3.1 架构原则

- **保留 Rust 核心 + egui 窗口**。先把一项需求从点击到结果做完整，再评估是否换组件。
- 跨语言组件（C++ Shell、C# WPF 原型、C 库）只在确有缺口时引入，每次只做一个，先验证再接入。
- 所有新引擎通过受控管道与主程序通信；主程序负责校验、冲突判定、确认和最终写入。

### 3.2 关键改动点

| 改动 | 文件 |
| --- | --- |
| 共享格式能力表 | 新建 `src/capabilities.rs`，`lib.rs`/`create.rs`/`extras.rs`/`edit.rs`/`dropzone.rs` 接入 |
| 分卷 ZIP 加密界面 | `src/bin/desktop/extras.rs` |
| ZIP 压缩级别 | `src/create.rs`、`src/main.rs`、`src/bin/desktop/extras.rs` |
| Zone.Identifier 补齐 | `src/bin/desktop/actions.rs`、`src/bin/newzip-sfx.rs`、`src/bin/desktop/external.rs`、`src/repair.rs` |
| 分卷合并预检与取消 | `src/other.rs` |
| 嵌套包浏览 | 新建 `src/bin/desktop/nested.rs`（或并入 `browser.rs`） |
| 保存回压缩包按钮 | `src/bin/desktop/external.rs`、`src/edit.rs` |
| 编辑前备份提示 | `src/bin/desktop/actions.rs`（`BackupNotice`/`backup_notice_ui`）、`src/bin/desktop/options.rs`（`backup_prompt`） |
| TGZ 一步解压 | `src/lib.rs`、`src/bin/desktop/dropzone.rs` |
| RAR/7Z 转 ZIP | `src/bin/desktop/convert.rs`（新建）、`src/lib.rs` |
| AMSI 逐项扫描 | `src/amsi.rs`、`src/extract.rs`（受限解码路径） |
| 任务内密码复用 | `src/bin/desktop/jobs.rs` |
| 自定义右键预设 | `src/bin/desktop/integration.rs` |

### 3.3 跨语言接入约定（沿用对照文档 §3）

增加读包引擎时：主程序分配任务编号，助手只读输入和专用暂存目录；助手分批回报条目编号、原始名称、大小、进度和错误；Rust 负责校验、冲突判定、确认和最终写入；双方通过受控管道交换消息，大文件走流；密码不写入命令行、日志或配置；助手崩溃、超时或取消时，主程序只清理本次暂存，保留原包。先用一次强制中止测试验证边界，再接入正式菜单。

---

## 四、验收标准

### 4.1 通用门禁（每个工作包都要过）

```powershell
cargo fmt --all --check
cargo clippy --release --all-features --all-targets --locked -- -D warnings
cargo test --release --all-features --locked --no-fail-fast
# 补引擎后 --include-ignored 全量
```

### 4.2 分阶段验收

每阶段完成 = 该阶段所有工作包的"验收要点"列全部通过，且：

- **GUI 改动**用 `verify-newzip` 驱动真实程序截图取证；
- **性能改动**用 `scripts/bench_compare.py` 跑对照矩阵；
- **不可逆操作**用自建样本和隔离存储验证取消、失败、续解；
- **第三方引擎接入**核对许可证、分发体积和错误处理。

### 4.3 对齐完成的判定

- Bandizip 8.03 免费功能在 NewZip 中全部有可用路径（可能流程不同，但用户目标可达）；
- 付费功能（修复、扫描、密码管理器）有等价物或如实降级提示；
- 性能目标按阶段 7 收口，两组（压缩、解压）都达标才算。

---

## 五、风险与约束

1. **不把"代码已写"当"功能可用"**——P2 多项缺口是验收欠账，阶段 0 必须先消化。
2. **不可逆操作的确认不能被绕过**——省空间解压、逐包删除、合并覆盖三类保持逐次确认。
3. **性能目标与功能对齐分开验收**——功能对齐不代表性能达标，性能收口单独一个阶段。
4. **便携版是 NewZip 独立优势**——Bandizip 8.0 已停止提供，保留并明确写入用户目录的偏好范围。
5. **不运行来源不明的程序**——自解压验收只跑自建样本；AMSI 扫描的"发现威胁"分支在干净环境用受控样本验证。

---

## 六、建议的下一步

**第一轮只做阶段 0 + 阶段 1**：

- 阶段 0 把"代码已写、没验收"的欠账清掉，确认最常用的操作可靠；
- 阶段 1 把格式能力表立起来，后续新增格式只需登记一次；
- 两个阶段都不引入新语言、不改架构，风险最小。

之后再按阶段 2→3→4→5→6 推进，阶段 7（性能）可与功能阶段并行。
