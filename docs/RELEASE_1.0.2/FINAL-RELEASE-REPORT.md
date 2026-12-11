# Cenro 1.0.2 最终执行报告

- 日期：2026-12-11
- 分支：`release/1.0.2`（基线 `v1.0.1` → `04b2c40`）
- 工作区：`F:\Project\Reader-release-1.0.2`
- 状态：**本地发布候选已完成，未推送、未发布、未合并 main。**

---

## 1. 结论

| 目标 | 状态 |
|---|---|
| P0-01 窄屏排序/视图入口 | 完成 |
| P0-02 阅读器首帧控制栏 | 完成（含「收起不重排」补充） |
| P0-03 设置恢复默认 | 完成（含安全区漏项补充） |
| P0-04 WebDAV 密码安全迁移 | 完成（DPAPI / 0600 / 启动迁移 / 失败提示 / 重试） |
| P0-05 CI 自动化测试 | 完成（test + smoke，打包门禁）；远端 Actions 未跑 |
| P0-06 版本号统一 | 完成（1.0.2，四处一致 + 检查脚本） |
| P1-01 文案与口径 | 完成 |
| P1-02 设置与书架细节 | 完成 |
| P1-03 动效批次 | 仅保留已合并的常驻进度线，其余延期 |

没有把翻译、OCR、双语导出带入 1.0.2；main 的未发布开发成果未被触碰。

---

## 2. 提交

```text
c24d147 fix(backup): 启动即迁移 WebDAV 明文，补迁移失败重试测试
77ad81b docs(release): 1.0.2 变更归档，补 G1/G2 报告与 P1 冒烟断言
a89933c chore(release): CI 强制测试与打包门禁，版本统一到 1.0.2
457738c feat(backup): WebDAV 密码迁入凭据层，配置不再落明文
c33be13 fix(reader): 工具栏收起不再改变正文让位
2c1dfbc ui: 第五轮审计的落点          ← cherry-pick b548d71
f0b25e3 docs(release): G0 发布基线核查与提交移植计划
```

另有本轮最终代码/报告提交（见分支 HEAD）。

---

## 3. 产物与校验和

| 产物 | 大小 | SHA-256 |
|---|---|---|
| `Cenro_1.0.2_x64-setup.exe` | 8.5 MiB | `a119bf8b3ebfdbe52d6c7d971ee5ddd9ca2559e3348e3fe8077297748f03c624` |
| `Cenro_1.0.2_x64_en-US.msi` | 22 MiB | `7724c880cd06c827b2190680cd53cf8a4c30016605542a8071b1df3a5a4279a1` |
| `Cenro-1.0.2-win-x64-portable.exe` | 24 MiB | `8cb57885bccf119ad7538b14188ba150502442802097eca7d1ab6681b2b80237` |
| `Cenro-1.0.2-android-arm64.apk` | 28 MiB | `e056d29b25682387143378f1fe9f0c8b91ee12dd49155c97e4ada9f2e055d426` |

- Windows exe 元数据：1.0.2 / 1.0.2。
- Android：`versionCode 1000002`、`versionName 1.0.2`，debug keystore 签名，`apksigner verify` 通过。
- 产物在本地 `release/`，该目录不入库。

---

## 4. 验证结果

| 检查 | 结果 |
|---|---|
| `check-version.mjs` | 四处 1.0.2 |
| `tsc --noEmit` | 通过 |
| `npm run build` | 通过 |
| `cargo test --lib` | 138 passed / 0 failed / 9 ignored |
| `cargo check --all-targets` | 通过 |
| `node scripts/smoke.mjs` | 51 项全部通过 |
| Windows 构建 | MSI + NSIS + 免安装 exe 成功 |
| Android 构建 | arm64 APK 成功并签名 |
| GitHub Actions | **未运行**（未 push） |

smoke 覆盖了 P0-01/02/03/06 与 P1-01/02 的可自动化验收点，
包括窄屏 393×420 菜单边界、首帧控制栏、收起前后让位一致、设置页重置、关于页版本。

---

## 5. 未执行（需人工/授权）

1. **真实文件测试与 GUI 手动回归**：混合导入、GBK、100MB PDF、标注闭环、
   隐私书架、真实 WebDAV 服务器。自动化覆盖了后端单测与 devMock 冒烟，但不等价于真机。
2. **Android 真机**：安装、触屏手势、系统返回键、覆盖升级。
3. **v1.0.1 → v1.0.2 覆盖升级**：书架/进度/标注/标签/设置保留、WebDAV 实际迁移。
4. **CI 远端**：推送后在 Actions 页面确认 test/smoke/build 全绿与失败拦截。
5. **发布渠道**：`v1.0.2` tag、GitHub Release、Gitee 同步、官网与 `/api/release`。
6. **合并回 main**：方案已准备（G5），需独立审查与确认后再执行。

---

## 6. 已知风险

| 风险 | 影响 | 说明 |
|---|---|---|
| 未真机验证 | 触屏/返回键/安装升级可能有差异 | smoke 为浏览器等价验证 |
| WebDAV 密码迁移仅单测 + 逻辑核对 | 极端文件权限场景 | 已覆盖失败保留、下次重试 |
| Android 构建绕过符号链接 | 构建流程与标准 CLI 不同 | 产物内容已核对；建议后续开启开发者模式复验 |
| 安装包未签名 | SmartScreen 提示未知发布者 | 与 1.0.1 相同 |
| CI 未远端运行 | 工作流可能有平台差异 | 推送后第一时间确认 |

---

## 7. 最终判断

1.0.2 的 P0 修复、凭据安全改造、CI 与版本统一均已完成本地实现与验证；
Windows/Android 产物均已生成。当前状态是**可提交发布评审的本地候选**，
不是已发布版本。后续 push、tag、Release、镜像与官网同步需用户明确授权。
