# Cenro 1.0.2 最终候选验收报告

- 日期：2026-12-11
- 分支：`release/1.0.2`（HEAD 见提交记录）
- 验收对象：已构建的 Windows / Android 1.0.2 候选产物
- 授权边界：未 push、未打 tag、未发布、未同步 Gitee、未部署官网、未执行 G5、未修改 main。

---

## 0. 结论摘要

| 验收项 | 结果 |
|---|---|
| 1. Android 真机 | **未运行**（无设备连接，无可用 AVD） |
| 2. 真实文件（Windows 真实后端） | **通过**（TXT 三编码 / 100MB PDF / 多卷 CBZ / EPUB / 标注闭环 / 重复扫描 / 封面） |
| 3. WebDAV 真实链路 | **通过**（18 项，含迁移失败保留与重启重试） |
| 4. v1.0.1 → v1.0.2 覆盖升级 | **通过**（11 项） |
| 5. 完整 `cargo test` + ignored 原因 | **通过**（138 passed / 0 failed / 9 ignored；其中 WebDAV ignored 测试已实际跑通） |
| 6. 产物版本 / 签名 / assets / SHA-256 | **通过** |

本轮**没有发现应用代码缺陷**；修复的只是验收脚本自身的参数与断言错误。
验收期间未改动发布代码，最终产物与校验和保持不变。

---

## 1. Android 真机验收

**状态：未运行。**

原因：

- `adb devices -l` 返回空列表，没有连接的真机。
- `emulator -list-avds` 返回空列表，没有可启动的 AVD。

因此以下项目全部**未在 Android 真机执行**，不标记通过：

- [ ] 排序、视图、分类入口
- [ ] 菜单内部滚动与边界
- [ ] 阅读器首帧控制栏
- [ ] 3 秒自动隐藏与重新计时
- [ ] 长按菜单
- [ ] 系统返回键

参考：1.0.2 的窄屏菜单、首帧控制栏、自动隐藏在无头浏览器 393×420 下已有 51 项 smoke 断言，
并已在 Windows 真实应用窗口里复测排序/视图/分类/首帧/自动隐藏；但**不能替代 Android 真机触屏与返回键验收**。

---

## 2. 真实文件验收（Windows 真实应用）

为避免触碰现有 283MB 书库，使用 Tauri `appDirectoriesOverride` 把数据目录指向
`F:\Project\Reader-acceptance\data-v102`，运行同源码的 debug 测试二进制。
测试书库：`F:\Project\Reader-acceptance\library`。

### 2.1 结果（28/28 通过）

| 项目 | 结果 | 证据 |
|---|---|---|
| GBK TXT | 通过，正文 1030 字，含「第一章」，无替换字符 | `ui-results.json` |
| UTF-8（BOM）TXT | 通过，正文 1030 字，BOM 未进入正文 | 同上 |
| UTF-8（无 BOM）TXT | 通过，正文 1030 字 | 同上 |
| 100MB PDF | 通过，104,858,246 字节，打开后 canvas=1，无错误 | 同上 |
| 多卷 CBZ（vol1/vol3） | 通过，图片加载，页码 `1 / 3` | 同上 |
| EPUB | 通过，正文渲染 | 同上 |
| 重复扫描 | 通过：第二次扫描 `added 0 / skipped 9 / removed 0`，10 本路径全部唯一 | rescan 探针输出 |
| 封面 | EPUB / 3 卷 CBZ 均 `ready` 且封面文件存在；TXT/PDF 为占位封面（设计如此） | rescan 探针输出 |
| 分类筛选 | 侧栏「电子书」筛选后 1 本 | `ui-results.json` |
| 标注新增 | 书签 / 高亮 / 笔记 3 条 | 同上 |
| 标注导出 JSON | 导出 3 条 | `annotations.json` |
| 标注删除 | 删除高亮后剩 2 条 | `ui-results.json` |
| JSON 回导 | `imported 1 / skipped 2 / total 3`，去重正确 | 同上 |
| 标签 / 进度 | 标签 2 个落库；进度 offset=100 保存 | 同上 |

说明：100MB PDF 是**结构合法的合成 PDF**（1 页正文 + 一个未引用的 100MB 流），
用于大文件读取与 xref 解析，不是真实扫描件；真实扫描件的 OCR 索引不在 1.0.2 范围。

### 2.2 阅读器首帧与自动隐藏（Windows 真实窗口）

- 首帧顶栏可见；
- 静置 3.4 秒不隐藏；
- 首次滚轮操作后 3 秒收起；
- 收起前后 `padding-top/bottom` 均为 `48px/40px`，正文让位不变。

---

## 3. WebDAV 真实验收

本地启动真实 WebDAV 服务（`scripts/dav-test-server.py`，独立密码），
通过真实 Tauri 命令完成全链路。**18/18 通过**（`webdav-results.json`）：

- [x] 新配置保存：`backup.json` 不含密码、无 `"password"` 字段；`secret-webdav.bin` 生成。
- [x] 读配置不回显密码，`has_password=true`。
- [x] 测试连接成功。
- [x] 上传 10 本书，远端出现备份 zip。
- [x] 列出远端备份。
- [x] 从云端恢复 10 本书、4 张封面；恢复后 3 条标注与标签仍在。
- [x] 删除远端备份。
- [x] 清除密码：凭据文件删除，`has_password=false`。
- [x] 旧版明文配置迁移：文件中的明文被移除，凭据文件生成。
- [x] 迁移后测试连接 / 上传 / 列出均可用。
- [x] 日志文件不含密码。

### 迁移失败保留 + 重启重试（真实运行）

1. 写入旧版明文 `backup.json` 并设为只读；
2. 启动 1.0.2：`legacy_migration_failed=true`、`has_password=false`、
   原文件明文仍在、凭据文件已写（失败状态明确，不冒充成功）；
3. 关闭应用，恢复文件可写；
4. 再次启动：`legacy_migration_failed=false`、`has_password=true`、
   原文件明文已移除、WebDAV 测试连接成功。

---

## 4. v1.0.1 → v1.0.2 覆盖升级

用 v1.0.1 与 v1.0.2 源码分别构建带相同数据目录覆盖的测试二进制，
在 `F:\Project\Reader-acceptance\data-upgrade` 上真实走一遍升级。**11/11 通过**
（`v101-state.json`、`v102-upgrade-results.json`）：

| 项目 | 1.0.1 写入 | 1.0.2 读取 |
|---|---|---|
| 版本 | 1.0.1 | 1.0.2 |
| 书架 | 10 本 | 10 本，路径唯一，不重复 |
| 阅读进度 | offset 200 | offset 200 |
| 标注 | 书签 + 笔记 2 条 | 2 条保留 |
| 标签 | 「升级验收」 | 保留 |
| 设置 | 字号 21 / dark / 列表视图 / 按添加时间 | 全部保留，界面实际应用 |
| WebDAV | 明文 `backup.json` | 启动迁移成功，无明文，连接可用 |

---

## 5. 完整测试与 ignored 原因

### 5.1 完整 `cargo test`

```text
test result: ok. 138 passed; 0 failed; 9 ignored
bin: 0 tests
doc-tests: 0 tests
```

### 5.2 9 个 ignored 测试的原因

| 测试 | 原因 | 本轮处理 |
|---|---|---|
| `backup::tests::webdav_smoke` | 需要外部 WebDAV 服务 | 已用本地服务器实际运行，**通过** |
| `docx::tests::dump_html` | 开发期辅助，需要 `CENRO_DOCX_SAMPLE/OUT` | 未运行（无样本） |
| `md::tests::dump_md` | 开发期辅助，需要 `CENRO_MD_SAMPLE/OUT` | 未运行 |
| `mobi::tests::decodes_real_huff_book` | 需要真实 HUFF 样本书 `READER_HUFF_SAMPLE` | 未运行（无版权样本） |
| `mobi::tests::probe_real_html_file` | 需要真实 HTML 样本 `READER_HTML_SAMPLE` | 未运行 |
| `ofd::tests::dump_page` | 开发期辅助，需要 `CENRO_OFD_SAMPLE/OUT` | 未运行 |
| `ofd::tests::renders_real_ofd_page` | 需要真实 OFD 样本 `CENRO_OFD_SAMPLE` | 未运行 |
| `scanner::tests::dump_scan` | 开发期辅助，需要 `CENRO_LIB` | 未运行 |
| `xlsx::tests::dump_xlsx` | 开发期辅助，需要 `CENRO_XLSX_SAMPLE/OUT` | 未运行 |

结论：ignored 全部是「外部样本 / 开发期 dump 辅助」，不是被跳过的核心断言；
其中唯一涉及外部服务的 WebDAV 冒烟已实际跑通。

---

## 6. 最终产物核对

| 产物 | 大小 | 版本 / 签名 | SHA-256 |
|---|---|---|---|
| `release/Cenro_1.0.2_x64-setup.exe` | 8.5 MiB | 文件名 1.0.2 | `a119bf8b3ebfdbe52d6c7d971ee5ddd9ca2559e3348e3fe8077297748f03c624` |
| `release/Cenro_1.0.2_x64_en-US.msi` | 22 MiB | 文件名 1.0.2 | `7724c880cd06c827b2190680cd53cf8a4c30016605542a8071b1df3a5a4279a1` |
| `release/Cenro-1.0.2-win-x64-portable.exe` | 24 MiB | Product/File 1.0.2 | `8cb57885bccf119ad7538b14188ba150502442802097eca7d1ab6681b2b80237` |
| `release/Cenro-1.0.2-android-arm64.apk` | 28 MiB | versionCode 1000002 / versionName 1.0.2 | `e056d29b25682387143378f1fe9f0c8b91ee12dd49155c97e4ada9f2e055d426` |

核对结果：

- [x] `check-version.mjs`：package / tauri / Cargo.toml / Cargo.lock 均为 1.0.2。
- [x] Windows 便携版 `ProductVersion = FileVersion = 1.0.2`。
- [x] APK `aapt2 dump badging`：`com.lumivox.cenro`，1000002 / 1.0.2，minSdk 26。
- [x] APK `apksigner verify` 通过（debug keystore，与 1.0.1 相同）。
- [x] APK 内 `lib/arm64-v8a/libcenro_lib.so` 存在。
- [x] APK 内前端 `assets/assets/index-BJZqdDiu.js` 与当前 `dist/` 一致（480,539 字节）。
- [x] 四个 SHA-256 已复算，与 G4 清单一致。

---

## 7. 未运行 / 待人工确认

1. **Android 真机全部交互项**（无设备）。
2. **真实扫描 PDF**（本轮用合成 100MB PDF；真实扫描件 OCR 不在 1.0.2 范围）。
3. **Windows 图形界面下的长按隐私手势、系统返回键**（桌面无返回键语义）。
4. **从安装包覆盖升级**：本轮用同源码的 1.0.1/1.0.2 测试二进制与同一数据目录验证；
   NSIS/MSI 安装器覆盖升级未执行。
5. 真实 WebDAV 公网服务：本轮使用本地 WebDAV 服务，未使用第三方网盘账号。

---

## 8. 验收结论

- Windows 侧的真实应用、真实文件、WebDAV 与升级链路均通过，未发现应用缺陷。
- Android 构建产物本身已核对（版本、签名、assets、SHA-256），但**真机交互未验收**。
- 发布代码与最终产物未因本轮验收发生变化，校验和保持不变。
- **暂停，等待下一步授权**（Android 真机验收或发布操作）。

---

## 9. 证据文件与复现方式

验收脚本与原始结果（均在仓库外，不进入发布包）：

```text
F:\Project\Reader-acceptance\
├── library\                     真实测试书库（TXT 三编码 / 100MB PDF / 3 卷 CBZ / EPUB）
├── data-v102\                   1.0.2 隔离数据目录（真实应用验收）
├── data-upgrade\                1.0.1 → 1.0.2 隔离数据目录
├── accept.mjs                   真实应用 28 项验收
├── webdav.mjs                   WebDAV 18 项验收
├── setup-v101.mjs               1.0.1 数据准备
├── verify-v102.mjs              升级后 11 项校验
├── ui-results.json              28 项结果
├── webdav-results.json          18 项结果
├── v101-state.json              1.0.1 初始状态
├── v102-upgrade-results.json    升级结果
└── annotations.json             标注导出 / 回导样本
```

隔离方式：Tauri `appDirectoriesOverride` 指向上述数据目录，
未触碰现有 `%APPDATA%\com.lumivox.cenro`（283MB 真实书库）。
WebDAV 服务为同仓 `scripts/dav-test-server.py` 的本地实例。

复现命令（需先启动对应隔离应用与本地 WebDAV 服务）：

```bash
node F:/Project/Reader-acceptance/accept.mjs
node F:/Project/Reader-acceptance/webdav.mjs
node F:/Project/Reader-acceptance/setup-v101.mjs
node F:/Project/Reader-acceptance/verify-v102.mjs
CENRO_DAV_URL=http://127.0.0.1:8765/ cargo test --lib webdav_smoke -- --ignored
```
