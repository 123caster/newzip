# NewZip 0.7.0 性能复测

本机 2,000 文件样本中，NewZip 常规解压的耗时中位数为 0.415 秒，Bandizip 为 0.907 秒，7-Zip 为 1.263 秒。NewZip 创建相同文件的 ZIP 用时 0.342 秒，比两者慢。创建和解压都超过两款工具三倍的目标没有达到。此处使用指定参数，7-Zip 创建启用单线程，未比较各工具的最优配置。结果不代表省空间解压、分卷或大型游戏的速度。

测试对象为从发布包独立解出的 newzip.exe，SHA-256 为 4848A251062EF35ABDBE39A7086891E90D9CA6E98C592EF13523C817468F6298。正式轮次的返回码、完整性和五次耗时中位数均已重新核对。原始 JSON 保存在本机 .work/v8/comparison-final/report.json。下文省略本机绝对路径。


生成时间：2026-12-20T14:31:58.245838+00:00

> 计时从进程启动到退出；CRC、源字节、SHA-256 和目录树校验均不计时。每个工具每个场景先执行 1 轮 warmup，统计只使用正式轮次，正式轮次轮换工具顺序。

## 环境与输入

- 平台：`Windows-11-10.0.26200-SP0`
- Python：`3.12.14`
- CPU 逻辑核心：32
- 文件：2000；目录：123；总字节：4060337
- 参数：seed=20261220，trials=5，jobs=4，max-depth=4，max-file-bytes=4096
- 参考 ZIP：由 NewZip 创建，2340843 字节，SHA-256 `95a773da4fedd1f72994491bdbfb97e6129ddaca99cdbd6cf8be080f27ccf4a1`，完整性=通过

所有 ZIP 的归档根均为输入目录的内容，不包含外层 `input` 目录。压缩率 = 压缩包大小 / 原始总字节。

## ZIP 创建

| 工具 | 状态 | 正式轮次 | median (s) | min (s) | max (s) | CPU median (s) | 峰值内存 median (bytes) | 包大小 median (bytes) | 压缩率 | 完整性 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| NewZip | ok | 5 | 0.342139 | 0.329880 | 0.359040 | 0.890625 | 9678848 | 2340843 | 0.5765 | 通过 |
| 7-Zip | ok | 5 | 0.219951 | 0.213879 | 0.234802 | 0.203125 | 10964992 | 2408160 | 0.5931 | 通过 |
| Bandizip | ok | 5 | 0.291826 | 0.283489 | 0.310460 | 0.250000 | 5558272 | 2322000 | 0.5719 | 通过 |

### NewZip 相对对照工具

| 对照 | speedup = baseline_median / newzip_median | 提升 | 是否 >3.0（提升超过200%） |
| --- | ---: | ---: | --- |
| 7-Zip | 0.642868x | -35.71% | 否 |
| Bandizip | 0.852945x | -14.71% | 否 |

## 同一参考 ZIP 完整解压

| 工具 | 状态 | 正式轮次 | median (s) | min (s) | max (s) | CPU median (s) | 峰值内存 median (bytes) | 包大小 median (bytes) | 压缩率 | 完整性 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| NewZip | ok | 5 | 0.414555 | 0.381026 | 0.429422 | 1.265625 | 8069120 | 2340843 | 0.5765 | 通过 |
| 7-Zip | ok | 5 | 1.263374 | 1.237254 | 1.279723 | 1.218750 | 4505600 | 2340843 | 0.5765 | 通过 |
| Bandizip | ok | 5 | 0.907107 | 0.895042 | 1.003959 | 0.875000 | 4018176 | 2340843 | 0.5765 | 通过 |

### NewZip 相对对照工具

| 对照 | speedup = baseline_median / newzip_median | 提升 | 是否 >3.0（提升超过200%） |
| --- | ---: | ---: | --- |
| 7-Zip | 3.047544x | 204.75% | 是 |
| Bandizip | 2.188148x | 118.81% | 否 |

## 工具版本与可用性

| 工具 | 状态 | 版本 | 路径/原因 |
| --- | --- | --- | --- |
| NewZip | available | newzip 0.7.0 | .work\v8\unpacked\newzip.exe |
| 7-Zip | available | 7-Zip 26.06 (x64) : Copyright (c) 1999-2026 Igor Pavlov : 2026-11-06 | vendor\7zip\7z.exe |
| Bandizip | available | 6.29.0.1（读取 EXE 文件版本） | bc64.exe |

Windows 上 CPU 和内存峰值均使用 Job Object（BasicAccountingInformation / PeakJobMemoryUsed）；其他平台 CPU 使用 os.times() 的 children 差值。
平台不支持或采集失败时 `memory_peak_bytes` 为 `null`，不将缺失值当作 0。
缺失 Bandizip 只标记 `unavailable`，不参与或伪造 speedup。
Bandizip 固定参数：创建 `a -fmt:zip -r -y <archive> *`（缺 `-r` 会静默漏掉子目录），解压 `x -o:<dest> -y <archive>`（开关必须在归档之前，否则会错误解到当前目录）；解压子进程在本次运行临时根下的独占 cwd 中执行，只写临时数据，该 cwd 必须保持为空。
