# G5 合并回 main 方案（未执行）

- 状态：**未执行**。按授权边界，合并回 main 需独立审查与用户确认。
- 基线：`v1.0.1` → `04b2c40`
- 发布分支：`release/1.0.2`
- main：`1f47bf8`（含全部翻译/OCR/性能/隐私未发布成果）

---

## 1. 基本原则

1. 发版与合并回 main 是两个操作；本报告只准备方案。
2. 使用可审查的合并提交（`merge --no-ff`），不直接覆盖 main。
3. 冲突解决以 **main 为底**，逐 hunk 重放 1.0.2 的稳定性改动；
   任何情况下不删除翻译设置、任务执行器、缓存、提示词、内嵌译文等文件或入口。
4. 合并前先在一个临时分支/独立 worktree 演练，测试通过后再由人工确认。

---

## 2. 合并预演冲突（`git merge-tree`）

`git merge-tree --write-tree main release/1.0.2` 报告 18 个冲突文件：

```text
.github/workflows/build.yml
CHANGELOG.md
README.md
package.json
scripts/smoke.mjs
src-tauri/src/backup.rs
src-tauri/src/commands.rs
src-tauri/src/secrets.rs
src/App.tsx
src/components/reader/EpubViewer.tsx
src/components/reader/HtmlViewer.tsx
src/components/reader/ReaderShell.tsx
src/components/settings/BackupSettings.tsx
src/components/settings/SettingsDrawer.tsx
src/components/shelf/ShelfList.tsx
src/lib/devMock.ts
src/styles/components.css
src/styles/reader.css
```

自动合并成功、无冲突的关键文件包括：`src/api.ts`、`src/lib/prefs.ts`、
`src/components/shelf/MenuShell.tsx`、`TopBar.tsx`、`BookCard.tsx`、`reader.css` 之外的大多数设置页等。
仍需在合并后逐项核对功能是否同时存在。

---

## 3. 逐文件解决策略

| 文件 | 冲突原因 | 解决方式 |
|---|---|---|
| `build.yml` | main 的 test job 与 release 的 smoke/版本步骤 | 取 release 版本（已含 main 的 test job）并补 `push main` 触发 |
| `CHANGELOG.md` | main 有翻译/OCR Unreleased，release 有 1.0.2 | **两者都保留**：main 的 Unreleased 不动，追加 1.0.2 区段 |
| `README.md` | main 已有「默认本地」等改动，release 改版本与凭据 | 取 release 的版本/凭据表，保留 main 其它文案 |
| `package.json` | main 有 `eval:translation`，release 改版本/prebuild | 版本 1.0.2，保留两边 scripts |
| `smoke.mjs` | main 有翻译断言，release 有 P0/P1/WebDAV 断言 | 两边都保留，合并重复的 `setInput` 等辅助函数 |
| `backup.rs` | main 含隐私导出改动 + db3aeb6；release 追加迁移失败/原子写 | 以 main 为底，重放 `legacy_migration_failed`、原子写入与警告逻辑，保留隐私范围参数 |
| `commands.rs` | main 有 jobs/privacy；release 加 `resolve_webdav` 与保存守卫 | 以 main 为底，加入 WebDAV 解析、清除命令、保存守卫；不引入 release 的旧恢复流程 |
| `secrets.rs` | add/add：main 含 translate_key 接口，release 精简为具名槽位 | 取 main 的版本（具名 API 一致），验证 WebDAV 测试与 0600/DPAPI |
| `App.tsx` | main 有翻译并发/任务面板；release 有阅读强调 | 以 main 为底，确认 `readingNowId` 与 `emphasis` 仍在 |
| `EpubViewer/HtmlViewer/ReaderShell` | main 有翻译内嵌 hooks；release 改注释与 chrome | 以 main 为底，保留翻译 hooks；chrome/`chromePinned` 已一致；注释取 release |
| `BackupSettings.tsx` | main 有隐私备份提示；release 有迁移警告/清除按钮 | 合并两者，保留隐私确认链与 `legacy_migration_failed` 提示 |
| `SettingsDrawer.tsx` | main 多「翻译」设置页；release 改 RESET 索引 | 取 main，保留 `READING/THEME/BACKGROUND_RESET` 与翻译入口 |
| `ShelfList.tsx` | main 有分页/记忆化；release 有「格式」与强调色 | 取 main，确认「格式」列与 `data-emphasis` 仍在 |
| `devMock.ts` | main 有翻译/内嵌 mock；release 有版本注入与凭据字段 | 两者合并：保留翻译 mock，补 `has_password` / `legacy_migration_failed` / `save_backup_config` / `clear_webdav_password` |
| `components.css` | 两边都改设置行、卡片、备份样式 | 合并：保留翻译样式与 `.backup-warn`、菜单分组、48px 行、卡片强调 |
| `reader.css` | main 有内嵌译文样式；release 改正文让位 | 取 main，删除 `[data-chrome]` 改 stage padding 的规则，保留进度线与翻译样式 |

---

## 4. 合并后必须验证

1. 翻译成果仍在：
   - `src-tauri/src/translate.rs`、`jobs.rs`、`jobs_worker.rs` 等文件存在；
   - 设置里有「翻译」页、阅读页有「翻译本章」与任务面板入口（main 原有）；
   - `grep -R "translate" src src-tauri/src` 结果不少于合并前。
2. 稳定性改动仍在：
   - `secrets` 具名槽位、`resolve_webdav`、迁移失败标记；
   - 窄屏三区菜单、首帧控制栏、恒定正文让位、各页 `*_RESET`。
3. 运行完整检查：
   ```bash
   npx tsc --noEmit
   npm run build
   npm run smoke          # 合并后的 smoke 同时含翻译与稳定性断言
   cd src-tauri && cargo test --lib
   cargo check --all-targets
   ```
4. 对比合并前后文件清单，确认没有翻译文件被删除。
5. 在一个真实书库上手动过一遍：EPUB 翻译内嵌、任务面板、WebDAV 迁移。

---

## 5. 人工执行建议

```bash
# 在独立 worktree 中演练，不直接动 main
git worktree add ../Reader-merge-1.0.2 main
cd ../Reader-merge-1.0.2
git switch -c merge/release-1.0.2
git merge --no-ff release/1.0.2
# 按上表解决冲突 → 运行第 4 节验证 → 提交 → 发起 PR 评审
```

在独立审查通过前，不执行 push、不合并到 `main`。
