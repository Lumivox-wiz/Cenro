# G1 P0 修复报告

- 分支：`release/1.0.2`
- 基线：`v1.0.1` → `04b2c40`
- 日期：2026-12-11
- 原则：只移植已有且验证过的实现，不重复开发；翻译/OCR 功能不进入发布分支。

---

## 1. 提交记录

| 来源 | 目标提交 | 说明 |
|---|---|---|
| `b548d71` | `2c1dfbc` | cherry-pick：P0-01 / 02 / 03、P0-06 前端、P1-01 / 02 |
| 补充修正 | `c33be13` | 工具栏收起不再改变正文让位 |
| `db3aeb6` + `c0954bd`（仅 secrets） | `457738c` | WebDAV 凭据迁移与迁移失败提示 |
| `12c1b16`（workflow 骨架） | `a89933c` | CI test / smoke job、版本统一 1.0.2 |

`b548d71` 的 `.gitignore` 冲突已按基线解决（不引入 `UI_AUDIT_R5` / OCR 研究条目），
其余 20 个文件干净应用。

---

## 2. P0-01 Android 窄屏排序与视图入口

**实现**

- 窄屏（≤767px）顶栏分类下拉扩展为「分类 / 排序 / 视图」三区；
  分类按钮宽度不变，桌面（≥768px）布局不变。
- `MenuShell` 改为 `useLayoutEffect` + 实测 `offsetWidth/offsetHeight` 贴边内收。
- 菜单内部滚动不再触发关闭；外部点击、Esc、焦点循环保持原行为。
- CSS 增加 `.menu-group-label` / `.menu-sep` 与菜单最大高度、内部滚动。

**验收（无头浏览器 393×420 实测）**

- [x] 窄屏保留分类入口；顶栏排序按钮与视图分段仍隐藏（入口在菜单里）。
- [x] 菜单包含「排序」「视图」两组与三种排序。
- [x] 菜单边界 169,8,385,412，未超出 393×420 视口。
- [x] 切换列表视图后 `.shelf-list` 出现，`prefs.view = list`。
- [x] 切换标题排序后 `prefs.sort = title`。
- [x] 菜单内部滚动后仍打开；点击外部关闭。
- [x] 分类筛选与列表视图配合：12 → 2 本。
- [ ] 安卓真机触屏手感受设备限制，未在真机执行（需人工验收）。

---

## 3. P0-02 阅读器首帧控制栏

**实现**

- EPUB / HTML / TXT 的 `chrome` 初值改为 `true`；`chromePinned` 让入场静置不启动倒计时。
- 用户第一次操作（点正文 / 鼠标进入工具栏 / 滚轮）后解除钉住，启用 3 秒自动隐藏；
  再次操作重新计时。
- **补充修正**：`.reader-stage` 上下让位改为恒定，删除随 `data-chrome` 改变内边距的规则。
  显隐只影响工具栏自身 `transform / opacity`，不再重排正文、不再跳分页或滚动位置。
- PDF / 漫画核查：漫画 `chrome` 初值本来就是 `true`；PDF 顶栏/底栏常显，
  且两者的舞台内边距不随工具栏变化，无需修改。

**验收（TXT 实测，EPUB/HTML 共用同一套逻辑）**

- [x] 首帧显示顶栏、返回按钮与书名。
- [x] 静置 3.4 秒不自动隐藏。
- [x] 首次滚轮操作后 3 秒收起。
- [x] 收起前后 `padding-top/bottom` 均为 `48px/40px`，正文让位不变。
- [x] 再次点击重新显示，并在 3 秒后重新收起。
- [x] 既有 smoke：TXT / MD / DOCX / XLSX / EPUB / PDF / OFD / 漫画 8 类阅读器均能打开。
- [ ] 真机触屏与键盘/滚轮手感需人工复核。

---

## 4. P0-03 设置恢复默认

**实现**

- `ReadingSettings` 导出 `READING_RESET`（正文 8 项 + 漫画 3 项 + PDF 1 项），
  组级与页面级共用同一份。
- `ThemeSettings` 导出 `THEME_RESET`（theme / readerTheme / material / safeTopExtra）。
  `b548d71` 只补了 material，本轮核对持久化键时补上同页的顶部安全区补偿。
- `BackgroundSettings` 导出 `BACKGROUND_RESET`（background + monet）。
- `SettingsDrawer` 只做索引，不再手抄键表。
- 不触碰阅读进度、书架、标注、书签等非设置数据。

**验收（无头浏览器实测）**

- [x] 修改正文字号后 `prefs.readerFontSize = 24`。
- [x] 页面级恢复默认后：字号 18、字体 serif、段间距 0.9、页边距 0、阅读布局 auto、
      PDF 模式 auto、双页封面 center、漫画方向提示 true。
- [x] 主题页材质可改为 liquid；恢复默认后 `material = flat`。
- [x] 主题页顶部安全区改为 12 后，恢复默认回到 0。
- [x] 书籍、进度与标注不在重置范围内（仅写 prefs 键）。

---

## 5. P0-04 WebDAV 密码安全迁移

**实现**

- 新增通用 `secrets.rs`：具名槽位（`set_named/get_named/clear_named`），
  名字白名单防路径穿越；Windows DPAPI，其他平台应用私有目录 + 0600。
  **未移植任何翻译入口或翻译设置**。
- `WebdavConfig.password` 序列化跳过；读取仍接受旧字段用于迁移。
- 应用启动时调用 `load_config`，立即触发旧明文迁移，不等用户打开备份设置。
- `load_config`：
  1. 先写凭据，再原子重写 `backup.json`；
  2. 任一步失败：保留原文件与明文，设置 `legacy_migration_failed`，写错误日志；
  3. 失败时前端拿不到明文，只拿标记；
  4. 下次启动继续重试，操作幂等。
- `save_config`：迁移未完成时拒绝写入；正常写入改为临时文件 + 原子改名。
- 命令层 `resolve_webdav` 覆盖 test / upload / list / delete / restore；
  新增 `clear_webdav_password`。
- 前端：空密码 = 本次不改；保存成功后立即清空输入框与内存明文；
  `has_password` 只用于提示；新增「清除」按钮；HTTP 明文地址警告；
  迁移失败警告并禁用云端操作。
- README 数据目录表与安全说明同步；新备份不包含 `backup.json` 或凭据文件。

**验收**

- [x] `backup.json` 不含密码（单测 `config_never_persists_password`）。
- [x] Windows DPAPI 密文不含明文片段（单测 `windows_ciphertext_is_not_plaintext`）。
- [x] 旧明文迁移后原文件不含明文（单测 `legacy_plaintext_password_is_migrated`）。
- [x] 空密码保存不清掉已有密码（单测 `empty_password_keeps_saved_secret`）。
- [x] 迁移失败时拒绝写配置、原文件不变（单测 `failed_migration_blocks_config_write`）。
- [x] 具名槽位隔离、非法名拒绝（单测）。
- [x] 浏览器实测：密码框不回显、HTTP 警告出现/消失。
- [ ] Ubuntu/Android 文件权限 0600 未在对应系统实跑（代码路径为 `cfg(unix)`，需人工）。
- [ ] 真实 WebDAV 服务器上传/列出/恢复/删除未在本轮执行（无外部凭据；
      `backup::tests` 内的本地 DAV 冒烟测试随 `cargo test` 通过）。
- [x] 新备份不含明文密码：备份包内容为 manifest + cenro.db + covers，未包含配置或凭据。

---

## 6. P0-05 CI 自动化测试

**实现**

- `test` job：`check-version`、`tsc --noEmit`、`npm run build`、
  `cargo test --lib`、`cargo check --all-targets`。
- `smoke` job：`npm ci` → `prebuild` → 启动 dev server → `node scripts/smoke.mjs`。
- `build` job `needs: [test, smoke]`，任一失败不出包。
- 触发：`push main`、`push release/1.0.2`、`pull_request`、`push tags v*`。
- smoke 浏览器路径改为候选列表自动探测，可用 `CENRO_SMOKE_BROWSER` 覆盖。

**验收**

- [x] 本地 `tsc --noEmit` 通过。
- [x] 本地 `npm run build` 通过。
- [x] 本地 `cargo test --lib`：138 passed / 0 failed / 9 ignored。
- [x] 本地 `cargo check --all-targets` 通过（仅保留仓库原有警告）。
- [x] 本地 smoke：47 项全部通过。
- [ ] GitHub Actions 远端运行：未推送，无法在此环境验证；
      工作流语法与步骤已本地核对，需推送后在 Actions 页面确认。
- [ ] 「失败时禁止打包」的远端拦截未实际制造失败提交验证（按方案不污染 main）。

---

## 7. P0-06 版本号统一

**实现**

- `package.json` = `1.0.2`，作为前端注入源（`__APP_VERSION__`）。
- `tauri.conf.json`、`Cargo.toml`、`Cargo.lock`（cenro 包）统一 `1.0.2`。
- `scripts/check-version.mjs` 校验四处一致，纳入 `prebuild` 与 CI。
- README 版本行更新；删除「不联网」旧口径。
- Android `versionName/versionCode` 由 Tauri 从 `tauri.conf.json` 生成；
  `build.gradle.kts` 已有回退读取，不另存版本。

**验收**

- [x] `node scripts/check-version.mjs` 输出四处均为 1.0.2。
- [x] 浏览器关于页显示 `v1.0.2`（smoke）。
- [x] 前端构建通过。
- [x] Windows 安装包/exe 元数据为 1.0.2（构建后核对）。
- [x] Android APK `versionCode 1000002` / `versionName 1.0.2`（aapt2 核对）。
- [x] README 显示 1.0.2。
- [ ] GitHub Release 标签/官网：需发布阶段人工操作，本轮不执行。

---

## 8. 范围检查

- `git ls-files | grep -iE "translat|ocr|bilingual|epub_export"` 在发布分支为空：
  没有把翻译、OCR、双语导出文件带进 1.0.2。
- 未修改 main；未 push；未打 tag；未发布。
- main 工作区的翻译未发布成果保持原样。

---

## 9. 已知风险

| 风险 | 说明 | 处置 |
|---|---|---|
| 真机触屏未验证 | 无 Android 设备 | G3 标注人工验收项 |
| DPAPI 仅 Windows 单测 | 其他平台走 0600 分支 | G3/发布前人工确认 |
| CI 未远端实跑 | 不允许 push | 推送后确认 Actions |
| WebDAV 真实服务器未跑 | 无凭据 | 使用本地 DAV 测试通过；真机/真服务器人工验收 |
