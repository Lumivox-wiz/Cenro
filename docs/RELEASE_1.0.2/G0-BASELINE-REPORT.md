# G0 发布基线核查报告

- 项目：Cenro / 岑序
- 目标版本：v1.0.2
- 核查日期：2026-12-11
- 核查方式：只读 Git 与源码核查，未修改 main 工作区
- 核查范围：tag、分支、工作区、未发布提交、翻译模块耦合、已存在的修复

---

## 1. 发布基线

| 项目 | 值 |
|---|---|
| v1.0.1 tag 对象 | `dce745c650e6de762db2c2af39225d411925027d`（annotated tag） |
| v1.0.1 对应提交 | `04b2c40725f24474a0fe748cbc58c2861edf05a0` |
| v1.0.1 提交时间 | 2026-11-19 23:11:00 +0800 |
| v1.0.1 提交标题 | `1.0.1：修 PDF 点击左右不翻页` |
| main HEAD | `1f47bf82f1075c0f3b3ef1715c958d8315396dc8` |
| main HEAD 时间 | 2026-12-07 14:03:37 +0800 |
| origin/main | `db3aeb6`（本地 main 领先 1 个提交，未推送） |
| gitee/main | `bd8fa4a` |
| v1.0.1..main | 32 个提交 |
| 发布分支 | `release/1.0.2`，从 `v1.0.1^{commit}` 创建 |
| 发布工作区 | `F:\Project\Reader-release-1.0.2`（独立 worktree） |

`git merge-base --is-ancestor v1.0.1 main` 通过：v1.0.1 是 main 的祖先。

---

## 2. 工作区状态与保护

main 工作区**不干净**，但所有修改都属于翻译系统的未发布开发成果：

已修改（20 个文件）：`.gitignore`、`CHANGELOG.md`、`package.json`、`scripts/smoke.mjs`、
`src-tauri/src/{commands,jobs,jobs_worker,lib,translate}.rs`、`src/App.tsx`、`src/api.ts`、
`src/components/reader/{EpubViewer,HtmlViewer,ReaderShell}.tsx`、
`src/components/settings/{LibrarySettings,TranslateSettings}.tsx`、
`src/lib/{devMock,prefs,translate,useInlineTranslation}.ts(x)`。

未跟踪（9 个目录/条目）：`.agents/skills/*`（项目技能）、`.qoder/repowiki/*`（知识库）、
`.codex/config.toml`（本地助手配置）。

核查结论：

- 这些修改围绕翻译并发、正文内嵌译文按章取数、译文缓存清理，属于翻译系统未发布成果。
- 未跟踪项是本地助手/知识库产物，不属于发布内容。
- **P0-01 / P0-02 / P0-03 在 main 工作区没有未提交代码**：`TopBar.tsx`、`MenuShell.tsx`、
  `SettingsDrawer.tsx`、三个阅读器组件的相关逻辑均无本地改动。

保护方式：**不在 main 工作区执行任何修改、暂存、stash、reset 或 checkout**。
所有 1.0.2 工作集中在独立 worktree `F:\Project\Reader-release-1.0.2` 的
`release/1.0.2` 分支完成，main 的未发布翻译成果保持原样。

---

## 3. 已存在的修复（避免重复实现）

### 3.1 提交 `b548d71`：第五轮 UI/UX 审计落点

该提交在 v1.0.1 之后、翻译/Ocr 提交之间，完整实现了：

- **P0-01**：窄屏顶栏分类下拉扩展为「分类 / 排序 / 视图」三区；
  `MenuShell` 改为按实测尺寸贴边内收、菜单内部滚动不误关。
- **P0-02**：EPUB / HTML / TXT 阅读器 `chrome` 初值改为 `true`；
  入场不设倒计时（`chromePinned`），首次操作后才启用 3 秒自动隐藏。
- **P0-03**：各设置页导出 `READING_RESET` / `THEME_RESET` / `BACKGROUND_RESET`，
  页面级与组级共用；补上主题页 `material`。
- **P0-06 的前端部分**：`devMock` 版本号改由 `__APP_VERSION__` 注入，
  `vite.config.ts` 从 `package.json` 读取并 define。
- **P1-01 / P1-02**：列表头「格式」、关于页与侧栏格式同源、品牌名去掉原生 title、
  设置首页 48px 单行、卡片标题去掉假高度、进度强调色只留最近在读的一本。
- 常驻进度线（P1-03 批次中的一项）。

**重复实现结论：P0-01 / P0-02 / P0-03 / P0-06 前端、P1-01 / P1-02 不重新开发，
以移植 `b548d71` 为主。**

### 3.2 提交 `db3aeb6`：WebDAV 密码迁入凭据层

已实现 P0-04 的绝大部分：

- `secrets.rs` 具名槽位 `set_named / get_named / configured_named / clear_named`。
- Windows 使用 DPAPI（`CryptProtectData` / `CryptUnprotectData`，当前用户作用域）。
- 其他平台使用应用私有目录 + 文件权限 0600。
- `WebdavConfig.password` 序列化时跳过；读取旧明文时迁移并重写 `backup.json`。
- 前端空密码 = 本次不改；`has_password` 只用于提示；新增 `clear_webdav_password`。
- 命令层 `resolve_webdav` 覆盖 test / upload / list / delete / restore。
- HTTP 明文地址警告。

**重复实现结论：P0-04 不重新设计，移植 `db3aeb6` 的凭据实现；
仅在 1.0.2 补「迁移失败必须明确提示」这一条计划要求。**

### 3.3 提交 `12c1b16`：CI 测试 job

已实现：

- 独立 `test` job：`tsc --noEmit`、`npm run build`、`cargo test --lib`、
  `cargo check --all-targets`。
- `build` job `needs: test`。
- `push main` 触发 CI。

**重复实现结论：CI 骨架直接移植 workflow；1.0.2 另外补 release/1.0.2 触发与 smoke 执行。**

### 3.4 已核查但未采用的其他提交

- `413a219` README 版本行：只到 1.0.1，本次会统一改为 1.0.2，不单独移植。
- `1f47bf8` 的版本注入部分：早于它的 `b548d71` 已包含，无需重复。
- `bd8fa4a` 扫描/重建封面互斥：v1.0.1 基线上扫描仍整趟持数据库锁，
  两趟维护本就串行，该锁在该基线是冗余的；不属于 1.0.2 已知问题，暂不移植。
- `117fb52` 隐私与数据完整性第一阶段：与 `jobs`（翻译任务）存在文件耦合，
  不属于 1.0.2 范围，暂不移植。
- `32de6d7` / `e560581` 后端止血：与 `translate.rs` 等翻译文件耦合，不属于 1.0.2 范围。
- `1a88a02` 动效批次：P1-03 可延期，暂不移植。

### 3.5 游离提交核查

`git fsck --lost-found` 发现 4 个 dangling commit，已逐个核查：

| 提交 | 内容 | 是否包含 P0 修复 |
|---|---|---|
| `08a28fa` | 删除 `docs/TRANSLATION_VERIFY.md` | 否 |
| `75a23bb` | perf 分支的基线检查 WIP | 否 |
| `d3f255b` | 翻译并发验收 + 双语导出 | 否（翻译） |
| `baff3f8` | 后端止血第一批 | 否 |

结论：不存在「已写但未挂分支」的 P0 修复，无需从 dangling commit 恢复。

---

## 4. 翻译系统与通用修复的耦合

### 4.1 `secrets.rs` 的来源

`secrets.rs` 在 v1.0.1 **不存在**，由翻译提交 `c0954bd` 引入（API Key 移出 localStorage）。
`db3aeb6` 的 WebDAV 凭据直接复用它。

处理原则（与方案 §1.2 一致）：**复用凭据模块，不接入任何翻译入口。**

具体做法：只把 `secrets.rs` 作为通用凭据层加入 release 分支，
不移植 `c0954bd` 的提示词、设置页、翻译命令等改动。
`secrets.rs` 中 `translate_key` 的旧接口在该分支没有调用方，
保留它可以与 main 保持同源，降低 G5 合并冲突，且不暴露任何 UI 入口。

### 4.2 命令层耦合

`db3aeb6` 基于 `117fb52`（隐私）之后的 `commands.rs`：
`webdav_restore` 已带 `restore_runtime_begin(&state.jobs)`。
v1.0.1 没有 `state.jobs` 运行协调器，因此 `db3aeb6` **不能整提交 cherry-pick**，
需要按 credential 相关 hunk 手工移植，保留 v1.0.1 的恢复流程。

### 4.3 前端耦合

`b548d71` 不触碰翻译文件，可整体移植；
`src/components/settings/BackupSettings.tsx` 在 `db3aeb6` 中只涉及凭据与 HTTP 警告，
与翻译设置页无交集。

### 4.4 文件冲突面

`devMock.ts`、`scripts/smoke.mjs`、`components.css` 同时被多个任务触及，
因此 1.0.2 采用**单写者顺序实施**，不启用多 Agent 并行修改同一工作区
（方案 §8 允许在仓库结构不适合并行时主动合并任务）。

---

## 5. 与计划的差异与补充项

`b548d71` 对 P0-02 的处理是「入场钉住、首次操作后才自动隐藏」，
但仍保留「工具栏显隐改变正文让位」的布局变化。

本次计划要求「自动隐藏时不引发正文重排」「收起时正文不跳行、不改变阅读位置」，
因此移植 `b548d71` 后需要**补充一处 CSS 修正**：
让阅读区上下让位保持恒定，仅工具栏自身做 `transform / opacity` 过渡。

P0-04 的 `db3aeb6` 在迁移失败时静默保留旧明文，下一次启动重试；
计划要求「迁移失败必须给出明确提示」。因此需要补充：

- 迁移失败时在内存中保留旧密码（本次会话仍可备份）；
- 配置回传 `legacy_migration_failed`，备份设置页显示警告；
- 原 `backup.json` 不移除明文，等待下次启动重试。

---

## 6. Gate G0 核对

- [x] v1.0.1 发布基线确认：tag `v1.0.1` → 提交 `04b2c40`。
- [x] main 与 tag 差异确认：32 个提交，已逐类归档。
- [x] 翻译相关提交及文件边界确认：见第 3、4 节。
- [x] `release/1.0.2` 创建成功：独立 worktree，基于 `04b2c40`。
- [x] 当前工作区已有修改得到明确保护：main 工作区不触碰，改动全部保留。
- [x] 发布提交移植计划完成：见 `G0-COMMIT-PORTING-PLAN.md`。

无需要用户决策的阻塞问题。按方案直接进入 G1。

---

## 7. 风险与人工动作

| 风险 | 影响 | 处置 |
|---|---|---|
| main 未提交翻译成果被误碰 | 丢失未发布开发成果 | 全程在独立 worktree 操作；不执行 stash/reset/clean |
| `db3aeb6` 与 v1.0.1 的恢复流程冲突 | WebDAV 恢复回归 | 只移植凭据 hunk，保留 v1.0.1 恢复路径；补后端单测 |
| smoke 依赖本机 Edge 与 dev server | CI 可能不稳定 | 先在本地跑通；CI 中显式启动 dev server，失败则如实报告 |
| Android 版本号由 Tauri 生成 | 无法在本机完整验证 APK | 增加版本一致性检查脚本；APK 元数据留待真机构建验证 |
| 无法自动验证真机触屏/窄屏 | P0-01/02 的触屏验收 | 本地浏览器窄屏 + 代码审查；真机项在 G3 标记为待人工验证 |
