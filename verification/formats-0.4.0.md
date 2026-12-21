## NewZip 黑盒格式自检

| 类别 | 用例 | 预期 | list | test | extract | read | 独立复核 | 结论 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 读取 | ZIP_STORED（sample-stored.zip） | 支持 | 通过 | 通过 | 通过（哈希） | 未执行 | ZIP；方法 STORED；未加密；4 文件哈希一致 | 通过 |
| 读取 | ZIP_DEFLATED（sample-deflated.zip） | 支持 | 通过 | 通过 | 通过（哈希） | 未执行 | ZIP；方法 DEFLATED；未加密；4 文件哈希一致 | 通过 |
| 读取 | ZIP_BZIP2（sample-bzip2.zip） | 不支持 | 通过 | 失败 | 失败 | 未执行 | ZIP；方法 BZIP2；未加密；4 文件哈希一致 | 不支持（仅 list） |
| 读取 | ZIP_LZMA（sample-lzma.zip） | 不支持 | 通过 | 失败 | 失败 | 未执行 | ZIP；方法 LZMA；未加密；4 文件哈希一致 | 不支持（仅 list） |
| 读取 | JAR（sample.jar，ZIP 改名，UTF-8） | 支持 | 通过 | 通过 | 通过（哈希） | 未执行 | ZIP/JAR；方法 DEFLATED；未加密；UTF-8 标志；4 文件哈希一致 | 通过 |
| 读取 | TAR（sample.tar） | 不支持 | 失败 | 失败 | 失败 | 未执行 | TAR；4 文件哈希一致 | 符合预期 |
| 读取 | TGZ（sample.tgz） | 不支持 | 失败 | 失败 | 失败 | 未执行 | TAR.GZ；4 文件哈希一致 | 符合预期 |
| 读取 | GZ（sample.gz） | 不支持 | 失败 | 失败 | 失败 | 未执行 | GZ；解压哈希一致 | 符合预期 |
| 读取 | BZ2（sample.bz2） | 不支持 | 失败 | 失败 | 失败 | 未执行 | BZ2；解压哈希一致 | 符合预期 |
| 读取 | XZ（sample.xz） | 不支持 | 失败 | 失败 | 失败 | 未执行 | XZ；解压哈希一致 | 符合预期 |
| 读取 | 7Z（sample.7z，Windows tar.exe 生成） | 支持 | 通过 | 通过 | 通过（哈希） | 通过 | 7z 签名已校验，且 tar.exe 可列出；tar.exe 独立解压 4 文件并与夹具哈希一致 | 通过 |
| 读取 | 普通 RAR（rar_binary_data.rar，libarchive 样本） | 支持 | 通过 | 通过 | 通过（哈希） | 通过 | tar.exe 独立解压 2 文件（作为比对基准） | 通过 |
| 读取 | 固实 RAR5（rar5_multiple_files_solid.rar，libarchive 样本） | 支持 | 通过 | 通过 | 通过（哈希） | 通过 | tar.exe 独立解压 4 文件（作为比对基准） | 通过 |
| 新建 | create → .zip（单目录仅存目录内容） | 支持 | 通过 | 通过 | 通过（哈希） | 未执行 | ZIP 容器；目录 STORED、文件 DEFLATE；4 个文件 SHA-256 一致 | 通过 |
| 新建 | create → .7z（非 .zip，拒绝且不产出） | 拒绝 | 跳过 | 跳过 | 跳过 | 跳过 | create 已拒绝；未生成文件（退出码 1） | 符合预期 |
| 新建 | create → .tar（非 .zip，拒绝且不产出） | 拒绝 | 跳过 | 跳过 | 跳过 | 跳过 | create 已拒绝；未生成文件（退出码 1） | 符合预期 |
| 新建 | create → .rar（非 .zip，拒绝且不产出） | 拒绝 | 跳过 | 跳过 | 跳过 | 跳过 | create 已拒绝；未生成文件（退出码 1） | 符合预期 |
| 加密 | AES-256 ZIP（7z.exe 生成，--password-stdin） | 支持 | 通过 | 通过 | 通过（哈希） | 通过 | 7z.exe 独立校验/解压 3 文件哈希一致；正确密码往返、错密拒绝且无残留 | 通过 |
| 加密 | ZipCrypto ZIP（7z.exe 生成，--password-stdin） | 支持 | 通过 | 通过 | 通过（哈希） | 通过 | 7z.exe 独立校验/解压 3 文件哈希一致；正确密码往返、错密拒绝且无残留 | 通过 |
| 加密 | create secure.zip 多项（AES-256，7z.exe 反向验证） | 支持 | 通过 | 通过 | 通过（哈希） | 通过 | 7z.exe 独立校验/解压 5 文件哈希一致；正确密码往返、错密拒绝且无残留 | 通过 |

> 支持用例：10/10 通过；不支持用例：10 个；跳过：0 个。
> 结果：通过。
