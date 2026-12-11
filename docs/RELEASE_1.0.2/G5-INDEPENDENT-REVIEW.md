# G5 合并回 main 前独立审查

- 日期：2026-12-11
- 审查范围：只读。未执行 merge / cherry-pick / rebase，未修改 main 工作区、release 代码或发布产物。
- 发布分支：`release/1.0.2` @ `a9700f670ce33d822ec0cbea676ce5893963291c`
- main：`1f47bf82f1075c0f3b3ef1715c958d8315396dc8`
- 基线：`v1.0.1` → `04b2c40`

> 本报告取代早先 G5 dry-run 的「18 个冲突文件」结论。以当前实际内容重新核对后为 **20 个冲突文件**；
> 旧清单遗漏了 `src-tauri/src/lib.rs` 与 `src/components/settings/ThemeSettings.tsx`。

---

## 1. 最新基线

### 1.1 提交与工作区

| 项目 | 值 |
|---|---|
| main HEAD | `1f47bf8`，2026-12-07 14:03 |
| main 已修改未提交 | **20 个文件** |
| main 未跟踪 | `.agents/`、`.codex/`、`.qoder/`、`AGENTS.md`、`GEMINI.md`、`docs/CENRO Translation T1.md`、`docs/translation/`、`scripts/eval-translation.mjs`、`scripts/translation-golden.json` |
| release HEAD | `a9700f6`，2026-12-11 21:06 |
| release 工作区 | 干净 |
| 已有 worktree | main、release/1.0.2 |

main 的 20 个已修改文件：

```text
.gitignore  CHANGELOG.md  package.json  scripts/smoke.mjs
src-tauri/src/{commands,jobs,jobs_worker,lib,translate}.rs
src/App.tsx  src/api.ts
src/components/reader/{EpubViewer,HtmlViewer,ReaderShell}.tsx
src/components/settings/{LibrarySettings,TranslateSettings}.tsx
src/lib/{devMock,prefs,translate,useInlineTranslation}.ts
```

### 1.2 当前冲突（20 个）

对已提交 main：20 个冲突。
对 main + 20 项 WIP 的只读快照（`git stash create` 对象 `b258e24`，未改动工作区）：仍是同样 20 个文件，
说明 WIP 不会改变冲突文件集合，但会加深其中若干文件的冲突内容。

```text
.github/workflows/build.yml
CHANGELOG.md
README.md
package.json
scripts/smoke.mjs
src-tauri/src/backup.rs
src-tauri/src/commands.rs
src-tauri/src/lib.rs
src-tauri/src/secrets.rs
src/App.tsx
src/components/reader/EpubViewer.tsx
src/components/reader/HtmlViewer.tsx
src/components/reader/ReaderShell.tsx
src/components/settings/BackupSettings.tsx
src/components/settings/SettingsDrawer.tsx
src/components/settings/ThemeSettings.tsx
src/components/shelf/ShelfList.tsx
src/lib/devMock.ts
src/styles/components.css
src/styles/reader.css
```

自动合并成功、但仍需人工核对的关键文件：
`src/api.ts`、`src/lib/prefs.ts`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock`、`src-tauri/tauri.conf.json`、
`.gitignore`、`src/components/shelf/{BookCard,MenuShell,TopBar}.tsx`、
`src/components/settings/{About,Reading,Background}Settings.tsx`、`vite.config.ts`、`src/vite-env.d.ts`。

---

## 2. 20 个冲突文件逐项审查

### 2.1 `.github/workflows/build.yml`

- **release 改动**：新增 `release/1.0.2` 触发、版本一致性步骤、独立 `smoke` job；
  `build` 改为 `needs: [test, smoke]`。它本身已包含 main 的 `test` job。
- **main 状态**：`test` job + `push main` 触发，无 smoke job。
- **推荐**：取 release 版本（已含 main 的 test job）。保留 `push main`、PR、tag 触发。
- **风险**：合并后 smoke job 会运行「翻译 + 并发 + P0/P1/WebDAV/窄屏」合并版 smoke；
  该脚本尚未在 CI 远端跑过。
- **合并后验证**：Actions 的 test/smoke/build 三 job；本地先跑合并版 smoke。

### 2.2 `CHANGELOG.md`

- **release 改动**：把 v1.0.1 基线中的 UI 审计条目归档为 `[1.0.2] - 2026-12-11`。
- **main 状态**：`[未发布]` 包含翻译、OCR、双语导出、CI、性能等条目；其中 UI 审计条目与 1.0.2 重复。
- **推荐**：以 main 的 `[未发布]` 为底：
  1. 保留全部翻译 / OCR / 双语导出 / 性能条目在 `[未发布]`；
  2. 把已在 1.0.2 发布的 UI 审计、窄屏、首帧、设置重置、WebDAV 凭据、CI/版本条目
     移入新的 `[1.0.2]`；
  3. 不要在 `[1.0.2]` 标记翻译功能已发布。
- **风险**：把翻译条目误归档为已发布，或把 1.0.2 修复留在未发布。
- **验证**：人工比对 `[1.0.2]` 与 G1/G2 报告；`[未发布]` 仍包含翻译条目。

### 2.3 `README.md`

- **release 改动**：v1.0.2、WebDAV 凭据说明与 `secret-webdav.bin`、去掉「不联网」旧口径；
  但使用 `docs/promo/...` 横幅，并把测试数量写成「125 项」。
- **main 状态**：`docs/assets/cenro-banner@2x.png`、测试数量「不写死」、v1.0.1。
- **推荐**：以 main 为底，只应用：
  - 版本 v1.0.2；
  - WebDAV 数据表与安全说明；
  - 「默认只读本地文件，主动配置 WebDAV 才联网」口径。
  **保留 main 的横幅路径与「数量不写死」写法。**
- **风险**：采用 release 整份 README 会导致横幅 404（main 已删除 `docs/promo/`），
  并把测试数量重新写死。
- **验证**：合并后检查 `docs/assets/cenro-banner@2x.png` 存在；README 版本 1.0.2。

### 2.4 `package.json`

- **release 改动**：版本 1.0.2；`prebuild` 增加 `check-version`；
  但删除了 main 的 `check:css` / `check:contrast`，也不含未提交的 `eval:translation`。
- **main 状态**：版本 1.0.1；`prebuild = check-css && copy-pdfjs`；
  有 `check:css`、`check:contrast`；WIP 增加 `eval:translation`。
- **推荐**：
  ```json
  "version": "1.0.2",
  "prebuild": "node scripts/check-version.mjs && node scripts/check-css.mjs && node scripts/copy-pdfjs-assets.mjs",
  "check:css": "node scripts/check-css.mjs",
  "check:contrast": "node scripts/check-contrast.mjs",
  "smoke": "node scripts/smoke.mjs",
  "eval:translation": "node scripts/eval-translation.mjs"
  ```
- **风险**：直接取 release 会移除 main 的 CSS 护栏脚本与翻译评测入口。
- **验证**：`npm run build`、`npm run check:css`、`node scripts/check-version.mjs`。

### 2.5 `scripts/smoke.mjs`

- **release 改动**：浏览器路径自动探测、P0-01 窄屏三区菜单、P0-02 首帧/自动隐藏/不重排、
  P0-03 设置重置、P1 细节、WebDAV 密码不回显；共 51 项（release 运行时）。
- **main 状态**：翻译入口/内嵌/缓存等断言；WebDAV 表单断言；WIP 增加翻译并发设置断言。
- **推荐**：以 main+WIP 为底，合并 release 的：
  - 浏览器候选路径探测；
  - 辅助函数 `prefs/setRange/clickButton/clickItem`；
  - P0/P1 断言块；
  - 窄屏 `NARROW_SCRIPT` 与 CDP `Emulation.setDeviceMetricsOverride`；
  - WebDAV「密码不回显」断言；
  - 设置子页返回后再关闭抽屉的收尾。
  保留翻译并发断言；WebDAV 表单块去重。
- **风险**：重复导航设置页导致断言互相干扰；合并版从 51 项增长到 60+ 项，必须实测。
- **验证**：`npm run dev` + `node scripts/smoke.mjs` 全绿；确认翻译断言与 P0/P1/窄屏断言都执行。

### 2.6 `src-tauri/src/backup.rs`

- **release 改动**：`legacy_migration_failed` 字段、失败保留/重试、拒绝在迁移未完成时写配置、
  原子写、迁移失败单测。
- **main 状态**：隐私第一阶段后的导出/恢复（`export_from_snapshot`、隐私书过滤）、
  db3aeb6 的凭据迁移（失败时静默、直接写）；没有失败标记与原子写。
- **推荐**：**以 main 为底**，只替换 `load_config` / `save_config` 的凭据相关 hunk，
  保留 main 的导出/恢复、隐私过滤与锁外 IO；补 `failed_migration_*` 两个测试。
- **风险**：取 release 整份会把隐私快照导出/恢复实现回退到 1.0.1 版本。
- **验证**：`cargo test --lib` 中 backup 全部测试；隐私导出测试；WebDAV 冒烟。

### 2.7 `src-tauri/src/commands.rs`

- **release 改动**：`save_backup_config` 迁移守卫、`resolve_webdav` 回填 `has_password`。
- **main 状态**：db3aeb6 的 `resolve_webdav`/`clear_webdav_password`；隐私、jobs、OCR、翻译命令；
  WebDAV 上传用 `snapshot_to_temp` 锁外 IO；恢复用 `restore_runtime_begin/finish`。
- **推荐**：以 main 为底，只应用：
  1. `save_backup_config` 的 `legacy_migration_failed` 守卫（冲突树已自动并入，核对即可）；
  2. `resolve_webdav` 中 `config.has_password = !config.password.is_empty();`。
  其余 release hunk（旧版锁内上传、旧恢复流程、旧 helper 签名）全部丢弃。
- **风险**：取 release 的 `webdav_upload` 会把上传重新变成全程持数据库锁；
  取 release 的 `webdav_restore` 会丢失 `restore_runtime_begin/finish` 协调。
- **验证**：WebDAV 上传/恢复；jobs/翻译命令；`cargo check`。

### 2.8 `src-tauri/src/lib.rs`

- **release 改动**：启动时 `backup::load_config(&data_dir)`；`mod secrets` 与
  `clear_webdav_password` 注册（main 已有）。
- **main 状态**：翻译/OCR/jobs 模块、`Arc<Mutex<Connection>>`、worker 启动、命令注册。
- **推荐**：以 main 为底，在 `backup_dir` 创建后加入启动迁移一行；
  **删除重复的 `mod secrets;`**（冲突树中出现了两处）；
  保留 main 的 jobs/OCR/translate 模块与命令注册。
- **风险**：取 release 会删除翻译执行器、OCR、翻译命令与 worker 启动。
- **验证**：`cargo check`；启动日志「翻译执行器已启动」；WebDAV 迁移。

### 2.9 `src-tauri/src/secrets.rs`（add/add）

- **release 改动**：精简为具名槽位，只服务 WebDAV。
- **main 状态**：具名槽位 + `translate_key` 旧接口；`commands.rs`、`jobs.rs`、`translate.rs`
  依赖 `secrets::get/set/configured/backend/clear`。
- **推荐**：**整份取 main**。WebDAV 只用 `set_named/get_named/clear_named`，main 版本已提供。
- **风险**：取 release 会导致翻译 Key 相关代码编译失败或静默丢功能。
- **验证**：`cargo test --lib secrets`；翻译 Key 设置/读取。

### 2.10 `src/App.tsx`

- **release 改动**：只有 b548d71 的阅读强调（main 已有）；相对 main 实际是旧版本。
- **main 状态**：翻译任务面板/并发、HTML 族内嵌、书架分页、FLIP/wash 等。
- **推荐**：**整份取 main**。
- **风险**：取 release 会删除翻译任务 UI、分页与动效。
- **验证**：书架分页；翻译面板；`emphasis` 进度条。

### 2.11 `src/components/reader/EpubViewer.tsx`

- **release 改动**：仅首帧注释更新（功能已由 CSS 与 b548d71 覆盖）。
- **main 状态**：翻译内嵌 hook、「翻译本章」入口、html 缓存。
- **推荐**：取 main；只把首帧注释替换为 release 的「正文让位恒定」说明（无功能影响）。
- **风险**：取 release 会移除翻译内嵌与入口。
- **验证**：EPUB 打开；「翻译本章」；正文内嵌译文。

### 2.12 `src/components/reader/HtmlViewer.tsx`

同上。main 还包含 HTML/MD/DOCX/XLSX 的翻译入口与内嵌；取 main。
验证：HTML 族打开与翻译内嵌。

### 2.13 `src/components/reader/ReaderShell.tsx`

同上。main 包含 TXT 内嵌翻译；取 main。
验证：TXT 打开、内嵌译文、首帧/自动隐藏。

### 2.14 `src/components/settings/BackupSettings.tsx`

- **release 改动**：迁移失败时停止写入、显示警告、禁用云端操作。
- **main 状态**：db3aeb6 的密码不回显/清除/HTTP 警告 + 隐私备份确认链。
- **推荐**：以 main 为底，只加入 `migrationFailed` 判断、警告条与按钮禁用；
  保留 main 的隐私确认与现有 HTTP 警告，避免重复。
- **风险**：重复 HTTP 警告/清除按钮；或覆盖隐私备份流程。
- **验证**：WebDAV 表单 smoke；迁移失败界面；隐私备份确认。

### 2.15 `src/components/settings/SettingsDrawer.tsx`

- **release 改动**：相对 main 删除了「翻译」设置页与 `TRANSLATE_RESET`。
- **main 状态**：翻译设置页、`TRANSLATE_RESET`、b548d71 的 RESET 索引。
- **推荐**：**整份取 main**，不应用 release 的删除。
- **风险**：取 release 会让翻译设置入口消失（编译仍通过，但功能丢失）。
- **验证**：设置页出现「翻译」；翻译设置可保存；`*_RESET` 仍在。

### 2.16 `src/components/settings/ThemeSettings.tsx`

- **release 改动**：`THEME_RESET` 增加 `safeTopExtra`，并更新注释。
- **main 状态**：有 `safeTopExtra` 控件，但 RESET 未包含。
- **推荐**：取 main + release 的注释与 `safeTopExtra` 一行。
- **风险**：低；漏掉则「恢复默认」不重置顶部安全区。
- **验证**：smoke「主题页恢复 material 与安全区」。

### 2.17 `src/components/shelf/ShelfList.tsx`

- **release 改动**：相对 main 是旧版本（无 `memo`、无 FLIP、无封面解码淡入）。
- **main 状态**：分页/记忆化/FLIP/懒加载淡入；「格式」列与强调色已在 main。
- **推荐**：**整份取 main**。
- **风险**：取 release 会丢失大书库性能优化与动效。
- **验证**：列表视图、「格式」列、分页加载、强调色。

### 2.18 `src/lib/devMock.ts`

- **release 改动**：`legacy_migration_failed`、`save_backup_config`、`clear_webdav_password` mock。
- **main 状态**：翻译/并发/内嵌 mock；db3aeb6 的 `has_password`；WIP 的 `translation_chapter_text` 等。
- **推荐**：以 main+WIP 为底，只补：
  - `legacy_migration_failed: false`；
  - `save_backup_config: () => null`；
  - `clear_webdav_password: () => null`。
  `has_password` 已在 main。
- **风险**：取 release 会删除翻译 mock，导致合并版 smoke 的翻译断言失败。
- **验证**：合并版 smoke；翻译页/并发/内嵌。

### 2.19 `src/styles/components.css`

- **release 改动**：相对 main 主要是旧值；`backup-warn` 已在 main（db3aeb6）。
- **main 状态**：设计 Token、翻译/OCR 样式、b548d71 设置行/卡片/菜单样式。
- **推荐**：**整份取 main**；只把 `.backup-warn` 注释改成「HTTP 明文与迁移失败」。
- **风险**：取 release 会丢失 Token 与翻译样式。
- **验证**：`check-css.mjs`；设置行高 48px；卡片强调；翻译面板样式。

### 2.20 `src/styles/reader.css`

- **release 改动**：删除随 `data-chrome` 改变 stage padding 的规则，改为恒定让位。
- **main 状态**：还有 `data-chrome` 的 off/on 规则与 stage transition；其余含翻译/阅读样式。
- **实际冲突树**：stage 规则已被自动合并删除，只剩
  `--safe-bottom` vs `--safe-bottom, 0px` 一处冲突。
- **推荐**：取 main 的 `var(--safe-bottom)`（main 已定义该变量）；
  确认 stage 的 off/on 规则与 transition 已删除。
- **风险**：若保留 off/on 规则，自动隐藏仍会重排正文。
- **验证**：smoke「收起不改变正文让位」；EPUB/HTML/TXT 首帧。

---

## 3. 翻译系统保护审查

### 3.1 必须保留的文件（main 独有）

```text
src-tauri/src/translate.rs  jobs.rs  jobs_worker.rs  ocr.rs  probe.rs  epub_export.rs
src/components/translate/JobPanel.tsx
src/components/settings/TranslateSettings.tsx
src/lib/translate.ts  jobs.ts  useInlineTranslation.ts  inlineTranslation.ts  ocr.ts
src/styles/jobs.css  ocr.css
```

release 分支没有这些文件；三方合并不会删除它们（v1.0.1 基线也没有，main 新增、release 未删）。
真正的风险在**整文件取 release** 的冲突解决方式：会删除 import、命令注册、设置页与 mock。

### 3.2 未提交成果

main 的 20 个已修改文件是翻译系统 WIP；另有未跟踪的翻译文档与评测脚本。
合并前必须先保护，否则 Git 会拒绝在脏工作区合并，任何 `stash/checkout` 操作都有丢失风险。

建议（需人工批准后执行）：

1. 记录 `main` = `1f47bf8`、release = `a9700f6`；
2. 在 main 上（或从 main 创建并最终接回的 `wip/translation-pre-1.0.2` 分支）
   提交 20 个已修改文件 + 明确列出的翻译未跟踪文件；
3. **不要**把 `.agents/`、`.codex/`、`.qoder/`、`AGENTS.md`、`GEMINI.md` 等本地助手配置
   提交到公开仓库；它们保持在本地未跟踪即可；
4. 提交后再重新跑一次 `merge-tree`，确认冲突集合（预计仍为 20 个，内容可能更复杂）。

### 3.3 关键编译依赖

- `commands.rs` / `jobs.rs` / `translate.rs` 调用 `secrets::get/set/configured/backend/clear`；
  因此 `secrets.rs` 必须取 main。
- 取 release 的 `lib.rs` 会删除 `mod translate/jobs/ocr` 与 20+ 命令注册；
  即使文件仍在，功能也不可用。
- 取 release 的 `App.tsx` / `SettingsDrawer.tsx` / reader 组件会删除翻译 UI 入口；
  TypeScript 仍可能通过，属于「静默功能丢失」，必须靠人工核对与 smoke 断言发现。

---

## 4. 发布分支完整性检查

### 4.1 没有把未发布功能带进 1.0.2

- `git ls-files | grep -iE "translat|ocr|bilingual|epub_export"` 在 release 分支为空。
- release 新增文件只有 `secrets.rs`（通用凭据）、`check-version.mjs` 和 G0–G5 文档。
- 无测试配置、无 `.testdata`、无验收脚本进入仓库；`release/` 产物被忽略。

### 4.2 release 相对 main 缺少、但不应在合并时丢失的内容

| 内容 | release 情况 | 合并处理 |
|---|---|---|
| `check:css` / `check:contrast` 脚本 | release 基线 v1.0.1 没有 | 保留 main 的 package.json 脚本，并并入 prebuild |
| Design Token / `tokens.css` | release 没有 | 合并取 main 的 CSS |
| 翻译/OCR/任务面板 | release 没有 | 合并取 main |
| 隐私第一阶段导出/恢复 | release 没有 | 合并取 main |
| `docs/promo` 横幅 | release 仍引用 | 合并取 main 的 `docs/assets` |
| 测试数量写法 | release 写死 125 | 取 main「不写死」 |

结论：release 分支作为 1.0.2 发布包是完整的；但**不能整分支覆盖 main**，
只能按第 2 节逐文件重放 1.0.2 修复。

### 4.3 1.0.2 包本身的已知边界

- 不包含 main 的隐私第一阶段、扫描/封面互斥、性能重构、翻译/OCR；
  这是 G0 明确的范围决定，不是遗漏。
- Android 真机交互未验收；Windows/Android 产物与校验和已核对。
- 发布产物已冻结；本轮审查不需要重建。

---

## 5. 推荐合并顺序

> 前提：先完成第 3.2 节的 WIP 保护提交，并取得人工批准。**不得在脏 main 工作区直接 merge。**

1. **冻结与备份**
   - 记录 `main=1f47bf8`、`release=a9700f6`、`v1.0.1=04b2c40`；
   - `git branch backup/main-pre-1.0.2 main`；
   - 把 WIP 固化为一个可回退的提交（建议在 main 上，或 `wip/translation-pre-1.0.2` 并接回）。
2. **建集成分支**
   - 从 WIP 提交创建 `integrate/release-1.0.2`；
   - 在独立 worktree 中操作，main 工作区保持不动。
3. **重新 dry-run**
   - `git merge-tree --write-tree --name-only integrate/release-1.0.2 release/1.0.2`
   - 与实际冲突清单对照。
4. **合并且只解决冲突**
   - `git merge --no-ff release/1.0.2`；
   - 按顺序：`secrets.rs` → `lib.rs` → `backup.rs` → `commands.rs` →
     `App.tsx` / 三个阅读器 / `SettingsDrawer` / `ShelfList` / `ThemeSettings` /
     `BackupSettings` / `devMock` / 两个 CSS →
     `package.json` / `smoke.mjs` / `build.yml` / `README` / `CHANGELOG`。
5. **验证**
   - 先跑第 6 节最小测试集；
   - 再人工过一遍翻译面板、内嵌译文、任务并发、WebDAV。
6. **人工评审**
   - `git diff --stat backup/main-pre-1.0.2..integrate/release-1.0.2`
   - 确认没有翻译文件被删除、没有 1.0.2 修复被回退。
7. **接回 main**
   - 评审通过后，把 main 快进/合并到集成提交；
   - 不 push、不打 tag（另行授权）。

---

## 6. 合并后最小必要测试集

```bash
node scripts/check-version.mjs          # 1.0.2 四处一致
npx tsc --noEmit
npm run build                           # prebuild 必须包含 check-version + check-css + pdfjs
node scripts/check-css.mjs
cd src-tauri && cargo test --lib
cargo check --all-targets
cd .. && npm run dev                    # 另一终端
node scripts/smoke.mjs                  # 合并版：翻译 + 并发 + P0/P1/WebDAV/窄屏
```

额外人工/功能检查：

- [ ] 翻译设置页存在；并发上限可选 1–4。
- [ ] EPUB / TXT / HTML 族「翻译本章」与正文内嵌仍在。
- [ ] 任务面板、缓存、导出入口仍在。
- [ ] WebDAV 保存/清除/旧明文迁移/失败重试。
- [ ] 阅读器首帧、自动隐藏、收起不重排。
- [ ] 窄屏三区菜单、设置重置、48px 行。

---

## 7. 回滚方案

| 阶段 | 回滚方式 |
|---|---|
| 仅在集成分支 | 删除 `integrate/release-1.0.2` 与临时 worktree；main 未动 |
| 已合入 main、未 push | 优先 `git revert -m 1 <merge-sha>`；如用户明确同意且无其它本地提交，可 `git reset --hard backup/main-pre-1.0.2` |
| 已合入 main、已 push | 只能 revert merge commit，不 force-push |
| 翻译 WIP 丢失 | 从 `backup/main-pre-1.0.2` 或 WIP 固化提交恢复；恢复后再核对 20 个文件 |
| 发布产物 | 本次合并不重建 1.0.2 产物；产物 SHA-256 保持不变 |

回滚前先确认 `git status`、备份分支和 WIP 提交 SHA；不要用 `git clean` 清理未跟踪翻译文档。

---

## 8. 尚未解决的问题

1. **main 未提交 WIP 必须先固化**：当前无法安全 merge；这是唯一硬阻塞。
2. 合并后的 smoke 断言数量与执行结果尚未实测（预期 60+ 项，含翻译与 P0/P1）。
3. CI 远端尚未运行合并版 workflow；smoke job 在 GitHub Actions 的稳定性未知。
4. release 分支没有 main 的 `check-css`/`check-contrast`/Token；
   合并时必须保留 main 版本，并在合并后补跑。
5. README 横幅路径与测试数量写法必须在冲突解决时保留 main 版本。
6. `lib.rs` 冲突中出现了重复 `mod secrets;`，必须在解决时去重。
7. `commands.rs` 的 WebDAV 上传/恢复冲突是**性能与恢复协调**相关，
   不能取 release 的旧实现。
8. Android 真机交互仍未验收（不阻塞 G5 合并，但阻塞「全平台发布完成」判断）。

---

## 9. GO / NO-GO

**结论：条件 GO（Conditional GO）。**

- **GO**：20 个冲突文件均有明确、可执行的解决策略；没有发现无法解决的代码冲突；
  翻译系统文件不会被三方合并删除。
- **NO-GO（立即 merge）**：main 仍有 20 个未提交翻译修改，直接 merge 不安全；
  合并版 smoke 与 CI 尚未实测。
- **转为 GO 的条件**：
  1. 经批准把 20 个 WIP 与翻译未跟踪文件固化为可回退提交（不含本地助手配置）；
  2. 在独立集成分支完成合并与冲突解决；
  3. 第 6 节最小测试集全绿，尤其是合并版 smoke 的翻译与 P0/P1 断言；
  4. 人工复核翻译文件与命令注册未减少。

满足以上条件后，才可把集成分支接回 main；本轮审查到此暂停，等待人工批准。
