# 游戏按需读取与桌面验证 · 0.3.0

2026 年 12 月 20 日，在 Windows 11 x64 本地 NTFS 目录验证。经用户确认已启用 Client-ProjFS，PrjFlt 正在运行。仅运行[本项目编译的两关测试程序](../scripts/game-fixture.rs)。以下结论不覆盖商业游戏。

## 从便携包解开后实测

| 包类型 | 第一次运行 | 第二次运行 | 故意失败 | 原包 |
| --- | --- | --- | --- | --- |
| ZIP | 2.425 秒 | 2.432 秒 | 识别退出码 42 | SHA-256 未变 |
| 固实 7Z | 2.475 秒 | 2.427 秒 | 识别退出码 42 | SHA-256 未变 |
| 非固实 7Z | 2.464 秒 | 2.452 秒 | 识别退出码 42 | SHA-256 未变 |
| 固实 RAR5 | 用 `--probe` 读取两项并检查写入、重开 | 未运行 EXE | 未测 | 只读样本 |

原始输出 中的秒数包含子进程主动等待的两秒，不能当成游戏加载速度。三组测试各用独立的本地数据目录。每组第二次运行沿用第一次的目录。主进程读到 33,256 字节，子进程读到 32,663 字节。每次结束时配置为 high，存档带有 stage2 和 reloaded，EXE 与关卡文件缓存均已清掉。对故意失败的样本，游戏返回 42，助手返回 1，符合预期。

### 怎样自己复测

1. 按[开发指南](../docs/开发指南.md)完成构建，在项目根目录新建空的 `target\example-game` 和它的子目录 `levels`。
2. 在根目录执行 `rustc --edition 2024 -O scripts/game-fixture.rs -o target/example-game/Adventure.exe`。复制 `design/home.png` 为 `levels/level1.dat`，复制 `design/drag.png` 为 `levels/level2.dat`，复制 `design/files.png` 为 `levels/unused.dat`。这里的 levels 都指上一步的子目录。
3. 在 example-game 里新建纯文本 `settings.ini`，只写 `low`。如要测试转入托盘，再创建 `wait-ms.txt` 并写入 `65000`。用 UTF-8 无 BOM 保存。把 example-game 单独压成一个 ZIP，输出到它的外面。
4. 在 NewZip 打开此包，双击自行编译的 Adventure.exe，确认可信并启动。普通测试没有游戏画面。等几秒后检查投影目录的 `journal.txt`、`save/slot1.sav` 和 `settings.ini`。再次启动应在日志中新增两行。
5. 需要验证异常时，在独立的测试 PowerShell 进程中设置环境变量 `NEWZIP_FIXTURE_FAIL` 为 `1`，从该进程启动测试副本，重复上一步。取消整包解压后不应产生完整目录。结束该测试会话以免环境变量影响下一次验证。

## 窗口检查

- 图形界面从 ZIP 打开 drag.png，右箭头切换到 files.png，Esc 返回列表。
- 未勾选可信来源时“按需启动”不可用。开发中一次 GUI 启动返回 1，显示“取消”和“整包解压”。取消后仍在原列表。该次旧界面未保留助手错误，根因待查。随后同一测试包用助手连续运行 10 次均成功。新版已补上助手错误摘要和筛选测试。
- 早期构建在隐藏后无法自行退出。修复后的长延时样本于 01:29:30 启动，01:29:40 主窗不可见，游戏、助手和 GUI 都在运行，01:30:25 仍在运行，01:30:49 三者均已退出。日志包含两关记录。关闭前可能短暂显示一次主窗。测试 GUI 与便携包中的 GUI 哈希一致。
- 未人工验证托盘菜单逐项恢复、隐藏期间恰好发生异常和真实大型游戏。需继续覆盖这些情况。

## 格式复测使用的外部样本

[格式报告](formats-0.3.0.md) 使用了 libarchive 测试集。源码包没有包含这些第三方样本。下列文件为 uuencode 文本，先用支持该编码的工具解码成二进制，再按表中名称放入同一目录。对照 SHA-256，若上游更新导致内容不同，先核对版本。将此目录交给 `check-formats.py --rar-dir`。两个样本均用 Windows tar.exe 独立解压比对。

| 来源与解码后的名称 | SHA-256 |
| --- | --- |
| [rar_binary_data.rar](https://raw.githubusercontent.com/libarchive/libarchive/master/libarchive/test/test_read_format_rar_binary_data.rar.uu) | `FCCF458E9A70E1D5B814CFBAD81DE52092FF865C07C82471B9EF68D8F1BC129F` |
| [rar5_multiple_files_solid.rar](https://raw.githubusercontent.com/libarchive/libarchive/master/libarchive/test/test_read_format_rar5_multiple_files_solid.rar.uu) | `0AA2C652C06304DEDD93019663C1D52D5E85055D5FDB8045BFCC4345B90B4A0F` |
