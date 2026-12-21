## NewZip 黑盒格式自检

| 类别 | 用例 | 预期 | list | test | extract | 独立复核 | 结论 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 读取 | ZIP_STORED（sample-stored.zip） | 支持 | 通过 | 通过 | 通过（哈希） | ZIP；方法 STORED；未加密；4 文件哈希一致 | 通过 |
| 读取 | ZIP_DEFLATED（sample-deflated.zip） | 支持 | 通过 | 通过 | 通过（哈希） | ZIP；方法 DEFLATED；未加密；4 文件哈希一致 | 通过 |
| 读取 | ZIP_BZIP2（sample-bzip2.zip） | 不支持 | 通过 | 失败 | 失败 | ZIP；方法 BZIP2；未加密；4 文件哈希一致 | 不支持（仅 list） |
| 读取 | ZIP_LZMA（sample-lzma.zip） | 不支持 | 通过 | 失败 | 失败 | ZIP；方法 LZMA；未加密；4 文件哈希一致 | 不支持（仅 list） |
| 读取 | JAR（sample.jar，ZIP 改名，UTF-8） | 支持 | 通过 | 通过 | 通过（哈希） | ZIP/JAR；方法 DEFLATED；未加密；UTF-8 标志；4 文件哈希一致 | 通过 |
| 读取 | TAR（sample.tar） | 不支持 | 失败 | 失败 | 失败 | TAR；4 文件哈希一致 | 符合预期 |
| 读取 | TGZ（sample.tgz） | 不支持 | 失败 | 失败 | 失败 | TAR.GZ；4 文件哈希一致 | 符合预期 |
| 读取 | GZ（sample.gz） | 不支持 | 失败 | 失败 | 失败 | GZ；解压哈希一致 | 符合预期 |
| 读取 | BZ2（sample.bz2） | 不支持 | 失败 | 失败 | 失败 | BZ2；解压哈希一致 | 符合预期 |
| 读取 | XZ（sample.xz） | 不支持 | 失败 | 失败 | 失败 | XZ；解压哈希一致 | 符合预期 |
| 读取 | 7Z（sample.7z，Windows tar.exe 生成） | 不支持 | 失败 | 失败 | 失败 | 7z 签名已校验，且 tar.exe 可列出 | 符合预期 |
| 新建 | create → .zip（实际应为 ZIP） | 支持 | 通过 | 通过 | 通过（哈希） | ZIP 容器；目录 STORED、文件 DEFLATE；4 个文件 SHA-256 一致 | 通过 |
| 新建 | create → .7z（实际应为 ZIP） | 支持 | 通过 | 通过 | 通过（哈希） | ZIP 容器；目录 STORED、文件 DEFLATE；4 个文件 SHA-256 一致 | 通过 |
| 新建 | create → .tar（实际应为 ZIP） | 支持 | 通过 | 通过 | 通过（哈希） | ZIP 容器；目录 STORED、文件 DEFLATE；4 个文件 SHA-256 一致 | 通过 |
| 新建 | create → .rar（实际应为 ZIP） | 支持 | 通过 | 通过 | 通过（哈希） | ZIP 容器；目录 STORED、文件 DEFLATE；4 个文件 SHA-256 一致 | 通过 |

> 支持用例：7/7 通过；不支持用例：8 个；跳过：0 个。
> 结果：通过。

### 补充样本

| 样本 | 列表 | 校验 | 解压 |
|---|---|---|---|
| [libarchive RAR 测试包](https://raw.githubusercontent.com/libarchive/libarchive/master/libarchive/test/test_read_format_rar.rar.uu) | 不支持 | 不支持 | 不支持 |
| Windows tar 创建的 AES-256 加密 ZIP（文件名公开） | 可见文件名 | 不支持 | 不支持 |

Windows tar 能列出 RAR 样本，使用密码也能还原加密 ZIP 中的文件并通过 SHA-256 比对。NewZip 拒绝解压后没有留下目标目录。
