# G3 集中回归测试报告

- 分支：`release/1.0.2`
- 日期：2026-12-11
- 环境：Windows 10.0.26100 / Node 24.22.1 / Rust stable / 无头 Edge
- 原则：未实际执行的项标记为「未运行」，不按通过处理。

---

## 1. 自动化测试

| 命令 | 结果 |
|---|---|
| `node scripts/check-version.mjs` | 通过，四处均为 1.0.2 |
| `npx tsc --noEmit` | 通过（无输出） |
| `npm run build` | 通过（vite 2166 modules） |
| `cargo test --lib` | **138 passed / 0 failed / 9 ignored** |
| `cargo check --all-targets` | 通过（仅保留仓库原有 3 类 warning） |
| `node scripts/smoke.mjs` | **51 项全部通过** |
| CI 远端运行 | **未运行**（未 push） |

### smoke 覆盖（51 项）

- 书架渲染与分类计数。
- TXT / MD / DOCX / XLSX / EPUB / PDF / OFD / 漫画 8 类阅读器。
- 书签、划词高亮、标注面板、PDF 文本层与点击翻页。
- 标签、批量操作、设置八页。
- WebDAV 表单、密码不回显、HTTP 警告出现/消失。
- **P0-01**：窄屏三区菜单、边界内收、内部滚动不关闭、列表/排序/分类组合。
- **P0-02**：TXT 首帧显示顶栏、静置不隐藏、操作后 3 秒收起、收起前后让位不变、重新计时。
- **P0-03**：阅读页与主题页页面级恢复默认（字号/字体/段距/页边距/材质）。
- **P0-05/06**：关于页显示 v1.0.2、设置首页 48px、列表头「格式」、关于页格式同源。

### Rust 单测新增覆盖

- `secrets`：具名槽位往返、清除幂等、空值清除、坏文件、槽位隔离、路径穿越拒绝、
  Windows DPAPI 密文不含明文。
- `backup`：配置不落明文、旧明文迁移、空密码保留、迁移失败拒绝写配置、
  Windows 只读文件模拟失败后下次启动继续迁移成功、备份包不含配置与凭据。

---

## 2. 构建产物

| 平台 | 产物 | 结果 |
|---|---|---|
| Windows | MSI 1.0.2 | 构建成功，21.15 MiB |
| Windows | NSIS 安装包 1.0.2 | 构建成功，8.45 MiB |
| Windows | 免安装 exe | 已复制为 `Cenro-1.0.2-win-x64-portable.exe`（24 MiB） |
| Android | arm64 APK | 构建成功，28 MiB；`versionCode 1000002` / `versionName 1.0.2` |

`cenro.exe` 元数据：`ProductVersion 1.0.2` / `FileVersion 1.0.2`。
Android APK 已用 debug keystore 签名并通过 `apksigner verify`；
包内包含 `lib/arm64-v8a/libcenro_lib.so` 与前端 assets。

构建说明：本机未开启 Windows 开发者模式，Tauri 在最后一步创建 `.so` 符号链接失败。
改用等价流程完成：`tauri android build` 先编译出 `libcenro_lib.so`（会在符号链接处退出），
手工复制进 `jniLibs/arm64-v8a`，再执行 `gradlew assembleUniversalRelease`
（排除会让 Rust 重编的 `rustBuild*` 任务），最后 zipalign + apksigner。
没有修改系统设置。

---

## 3. 真实文件测试

**未运行**。本轮没有可自动化的 GUI 书库环境；以下项目需要人工在真实应用里完成：

- 混合导入 TXT / CBZ / PDF / EPUB，检查重复入库、封面与分类。
- TXT 编码：UTF-8 / GBK / 无 BOM。
- 100MB 级扫描 PDF、多卷漫画。
- 标注闭环：TXT/EPUB/PDF 划线、笔记、导出 MD/JSON、删除、JSON 回导。
- 隐私书架：移入、上锁、搜索与统计隐藏、解锁、备份不含隐私标注。
- WebDAV：新配置、旧配置升级迁移、上传/列出/恢复/删除、备份与恢复。

现有自动化能覆盖的部分：`cargo test` 内的扫描、备份/恢复、隐私范围、本地 DAV 冒烟；
formats 的解析单测。其余标记为人工验收。

---

## 4. 多端测试

**未运行**（无 Android 真机，未启动桌面 GUI 手动点测）。

- Android 真机：窄屏排序/视图、分类筛选、首帧控制栏、长按菜单、返回键、菜单边界。
  已在无头浏览器 393×420 下通过等价断言，但触屏手势与系统返回键仍需真机确认。
- Windows：阅读器首帧、设置重置、WebDAV 凭据、安装包版本、便携版、覆盖升级。
  安装包与元数据已构建；GUI 点击测试未执行。

---

## 5. 升级测试

**部分验证**：

- [x] 旧版 `backup.json` 明文密码迁移、失败保留、下次启动重试（单测）。
- [x] 配置/凭据不进入备份包（代码核对与备份测试）。
- [ ] 从 v1.0.1 覆盖安装 v1.0.2 后的书架、进度、标注、标签、设置保留：**未运行**，
      需要人工安装包升级验证。
- [ ] 不重复入库、配置不丢失：**未运行**，随升级测试人工确认。

---

## 6. 结论

- 代码级与浏览器级回归通过：138 个 Rust 单测、51 项 smoke、类型检查、构建。
- Windows 三个产物与 Android arm64 APK 均已用最终代码重新构建。
- 真实文件、真机手势与覆盖升级仍需人工验收；本轮不将它们标记为完成。

### Android 构建结果

- 产物：`release/Cenro-1.0.2-android-arm64.apk`（28 MiB）。
- `aapt2 dump badging`：`versionCode='1000002'`、`versionName='1.0.2'`、
  `minSdkVersion 26`、`targetSdkVersion 37`。
- `apksigner verify`：通过（debug keystore，与 1.0.1 一致）。
- 包内确认：`lib/arm64-v8a/libcenro_lib.so`、`assets/index.html`。
- 未执行：真机安装与运行、升级覆盖安装。
