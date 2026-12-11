# G0 提交移植计划

- 发布分支：`release/1.0.2`
- 基线提交：`04b2c40`（`v1.0.1^{commit}`）
- 工作区：`F:\Project\Reader-release-1.0.2`
- 原则：只移植稳定性修复；翻译、OCR、性能重构与隐私第一阶段留在 main，不进 1.0.2 发布包。

---

## 1. 移植总览

| 目标 | 来源提交 | 移植方式 | 预计冲突 | 备注 |
|---|---|---|---|---|
| P0-01 窄屏排序/视图入口 | `b548d71` | 整提交 cherry-pick | `.gitignore` 一处 | 丢弃 OCR/UI_AUDIT 的 ignore 行 |
| P0-02 阅读器首帧控制栏 | `b548d71` | 同上 | 无 | 追加「收起不重排」CSS 修正 |
| P0-03 设置恢复默认 | `b548d71` | 同上 | 无 | 页面级/组级共用 `*_RESET` |
| P0-06 版本号统一（前端） | `b548d71` | 同上 | 无 | `__APP_VERSION__` 构建期注入 |
| P1-01 文案与格式口径 | `b548d71` | 同上 | 无 | 列表头「格式」、关于页同源 |
| P1-02 设置与书架细节 | `b548d71` | 同上 | 无 | 48px 行、卡片进度强调 |
| P0-04 WebDAV 凭据迁移 | `db3aeb6` + `c0954bd`（仅 `secrets.rs`） | 手工移植 | `backup.rs` / `commands.rs` | 不整提交 cherry-pick |
| P0-05 CI 测试 | `12c1b16`（仅 workflow） | 手工移植 workflow | 无 | 增加 release 分支触发与 smoke |
| P0-06 版本号 1.0.2 | 新提交 | 手工修改 | 无 | package / tauri / Cargo / README |

`b548d71` 的 `git apply --check --3way` 结果：21 个文件中 20 个干净，
仅 `.gitignore` 冲突（该 hunk 与发布无关，直接取基线版本）。

---

## 2. 实施顺序与验收

### 步骤 1：移植 `b548d71`（P0-01 / 02 / 03 / 06 前端，P1-01 / 02）

1. `git cherry-pick -x b548d71`，解决 `.gitignore` 冲突：
   保留基线内容，不引入 `UI_AUDIT_R5` / OCR 研究条目。
2. 保留提交内的 CHANGELOG「未发布」条目，G4 再归档到 1.0.2。
3. 补充 P0-02 的「收起不重排」修正：
   - 阅读区上下让位保持恒定，不再随 `data-chrome` 改变；
   - 工具栏自身只做 `transform / opacity` 过渡；
   - 检查 EPUB / HTML / TXT / 漫画 / PDF 的首帧与收起行为。
4. 针对性验证：
   - `npx tsc --noEmit`
   - `npm run build`
   - 本地 dev server 窄屏（375 / 393 / 767 / 768 / 1440）手动核对三区菜单与设置重置。
5. 记录：原始提交 `b548d71` → 目标提交（cherry-pick 后哈希）。

验收对应：P0-01、P0-02、P0-03、P0-06（前端部分）、P1-01、P1-02。

### 步骤 2：移植 WebDAV 凭据（P0-04）

1. 从 `db3aeb6` 取出 `src-tauri/src/secrets.rs`，作为新文件加入 release 分支。
   - 保留 DPAPI / 0600 / 具名槽位 / 路径穿越校验；
   - 不加入任何翻译设置入口或翻译命令。
2. 手工移植 `backup.rs`：
   - `WebdavConfig` 增加 `skip_serializing` 的 password 与 `has_password`；
   - `load_config` 旧明文迁移 + 重写；
   - `save_config` 先写凭据、再写不含密码的 JSON；
   - 补迁移失败标记 `legacy_migration_failed`，失败时保留旧明文与内存密码。
3. 手工移植 `commands.rs`：
   - 增加 `resolve_webdav` 与 `clear_webdav_password`；
   - `webdav_test / upload / list / delete / restore` 全部走解析后的配置；
   - **不引入** `restore_runtime_begin` 等翻译/隐私运行协调代码，保留 v1.0.1 恢复流程。
4. 前端：
   - `api.ts` 增加 `has_password` 与 `clearPassword`；
   - `BackupSettings.tsx` 空密码不改、保存后清空输入、清除按钮、HTTP 警告、
     迁移失败警告；
   - `devMock.ts` 补 `has_password` / `legacy_migration_failed`；
   - `components.css` 增加 `.backup-warn`。
5. 测试：
   - `cargo test --lib`（含 secrets 隔离、路径穿越、配置不落明文、旧明文迁移、
     空密码保留、迁移失败保留旧配置）
   - `npx tsc --noEmit`
   - 浏览器预览：读配置不回显密码、清除后 `has_password=false`、HTTP 警告出现/消失。
6. 记录：原始提交 `db3aeb6` + `c0954bd`（仅 secrets） → 目标提交。

验收对应：P0-04 全部条目（真机 DPAPI 与 Android 文件权限在 G3 标注人工验证）。

### 步骤 3：CI（P0-05）

1. 以 `12c1b16` 的 workflow 为骨架，新增 `test` job：
   `npm ci`、`npx tsc --noEmit`、`npm run build`、`cargo test --lib`、
   `cargo check --all-targets`。
2. 触发条件：`pull_request`、`push main`、`push release/1.0.2`、`push tags v*`。
3. `build` job 加 `needs: test`，测试失败禁止打包。
4. smoke：
   - 先确认本机 `npm run dev` + `node scripts/smoke.mjs` 可跑通；
   - CI 中增加显式启动 dev server 与等待端口的步骤；
   - 若 CI 环境无法稳定运行 Edge，则如实记录为「本地通过、CI 未启用」，
     不伪造通过状态。
5. 不修改 main，不制造失败提交验证拦截；如需验证，使用临时分支。

验收对应：P0-05 全部条目（失败拦截的可验证部分在临时分支或本地推演中说明）。

### 步骤 4：版本号（P0-06）

1. 统一修改：`package.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`、
   `src-tauri/Cargo.lock`（cenro 包版本）、`README.md`。
2. 新增 `scripts/check-version.mjs`：校验三处版本一致，供 `prebuild` 与 CI 调用。
3. Android：`versionName` 由 Tauri 从 `tauri.conf.json` 写入 `tauri.properties`，
   `build.gradle.kts` 已有回退读取；本机无法完整构建 APK 时，记录为待真机验证项。
4. 验证：`node scripts/check-version.mjs`、`npm run build`、浏览器关于页显示 1.0.2。

验收对应：P0-06（Windows 安装包/APK 元数据在 G3 真机构建时验证）。

---

## 3. 不移植的提交与理由

| 提交 | 内容 | 理由 |
|---|---|---|
| `c3bfe45` | B1 正文内嵌译文 | 翻译功能，明确不进入 1.0.2 |
| `117fb52` | 隐私与数据完整性第一阶段 | 与翻译 jobs 耦合，非 1.0.2 已知问题 |
| `bd8fa4a` | 扫描/重建封面互斥 | v1.0.1 基线已由数据库锁串行，非必要 |
| `e560581` / `32de6d7` / `baff3f8` | 后端止血/性能 | 与 translate/jobs 耦合，非 1.0.2 已知问题 |
| `72802ad` | Design Token S1/S2 | 非 1.0.2 必需，避免无关重构 |
| `bdc7496` | 并发验收 + 双语导出 | 翻译功能 |
| `76f73ae` / `21fae49` / `cd5f7b8` / `f3aec24` / `a4ea156` / `e8f2017` | 翻译任务引擎与入口 | 翻译功能 |
| `c0954bd` | 提示词/密钥改造 | 仅取 `secrets.rs` 通用凭据模块 |
| `1a88a02` | 动效批次 | P1-03 可延期 |
| `f8008a9` / `52de728` / `a2a071c` | 翻译缓存/报错/设置页 | 翻译功能 |
| `078faff` / `c4ec259` / `0b33032` / `5763cca` / `0b2904c` | 漫画翻译与 OCR | 明确不进入 1.0.2 |
| `12c1b16` 的代码部分 | 缓存身份与放锁 | 仅取 workflow |
| `1f47bf8` | 低风险优化 + HTML 族翻译内嵌 | 与翻译耦合；其中版本注入已由 `b548d71` 包含 |
| `b666809` | 双语导出修正 | 翻译功能 |
| `57a37dc` / `c7c9312` / `1f58686` / `413a219` | 文档/素材/README 版本 | 不做无意义移植，G4 统一更新 README |
| `08a28fa` / `75a23bb` / `d3f255b` / `baff3f8` | dangling commits | 不含 P0 修复，或属翻译/性能 |

---

## 4. 冲突与保护约定

1. 任何移植出现超出 `.gitignore` 的冲突，先停下核对，不 `checkout --ours/--theirs` 整文件覆盖。
2. `backup.rs` / `commands.rs` 冲突按 hunk 逐段解决，禁止把翻译或隐私运行协调代码带进发布分支。
3. `devMock.ts` / `scripts/smoke.mjs` / `components.css` 由同一写者顺序修改，避免交叉覆盖。
4. 每次提交记录：来源提交、目标提交、丢弃的 hunk 与原因。
5. 不修改 main、不 push、不 tag、不发布。

---

## 5. 提交记录（执行中回填）

| 来源 | 目标提交 | 说明 |
|---|---|---|
| `b548d71` | `2c1dfbc` | cherry-pick 移植 P0-01/02/03/06 前端 + P1-01/02；丢弃 `.gitignore` hunk |
| 补充修正 | `c33be13` | P0-02 正文让位恒定，收起不重排 |
| `db3aeb6` + `c0954bd`（仅 secrets） | `457738c` | WebDAV 凭据；补迁移失败提示与原子写 |
| `12c1b16`（workflow） | `a89933c` | CI test/smoke job + 版本统一 1.0.2 |
| 补充修正 | `c24d147` | 启动即迁移、失败重试测试、CI dev server 启动方式 |
| 文档 | `f0b25e3` / `77ad81b` | G0 报告、变更归档与 G1/G2 报告 |
