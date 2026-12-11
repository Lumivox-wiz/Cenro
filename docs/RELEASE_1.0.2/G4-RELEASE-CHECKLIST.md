# G4 发布准备检查单

- 分支：`release/1.0.2`
- 日期：2026-12-11
- 授权边界：只做本地准备；不 push、不建 GitHub Release、不同步 Gitee、不部署官网。

---

## 1. 文档

- [x] `CHANGELOG.md`：原「未发布」区段归档为 `[1.0.2] - 2026-12-11`；
      补 WebDAV 凭据安全、CI 与版本号统一。
- [x] `docs/release-notes.md`：更新版本、下载文件名、修复清单、升级与凭据说明。
- [x] `README.md`：版本 v1.0.2；删除「不联网」旧口径；数据目录表改为
      `backup.json` 不含密码，新增 `secret-webdav.bin`；补凭据说明。
- [x] 翻译、OCR、双语导出没有写入本分支 CHANGELOG（它们只存在于 main 的未发布区段）。

## 2. 构建产物（本地）

| 产物 | 路径 | 大小 | SHA-256 |
|---|---|---|---|
| Windows 安装版（NSIS） | `release/Cenro_1.0.2_x64-setup.exe` | 8.5 MiB | `a119bf8b3ebfdbe52d6c7d971ee5ddd9ca2559e3348e3fe8077297748f03c624` |
| Windows MSI | `release/Cenro_1.0.2_x64_en-US.msi` | 22 MiB | `7724c880cd06c827b2190680cd53cf8a4c30016605542a8071b1df3a5a4279a1` |
| Windows 免安装 | `release/Cenro-1.0.2-win-x64-portable.exe` | 24 MiB | `8cb57885bccf119ad7538b14188ba150502442802097eca7d1ab6681b2b80237` |
| Android arm64 APK | `release/Cenro-1.0.2-android-arm64.apk` | 28 MiB | `e056d29b25682387143378f1fe9f0c8b91ee12dd49155c97e4ada9f2e055d426` |

- [x] `cenro.exe` 元数据 `ProductVersion = 1.0.2`、`FileVersion = 1.0.2`。
- [x] 安装包文件名带 `1.0.2`。
- [x] Android APK `versionCode 1000002` / `versionName 1.0.2`，签名校验通过。

产物目录 `release/` 已被 `.gitignore` 忽略，不进入仓库。

## 3. 渠道发布（未执行，需人工授权）

- [ ] 创建并推送 `v1.0.2` tag。
- [ ] 创建 GitHub Release，附三个平台产物与 SHA-256。
- [ ] Gitee 镜像同步并验证文件存在。
- [ ] 官网产品页版本、下载地址与 `/api/release` 同步。
- [ ] 官网安全说明与 README 口径一致。

以上均属「需要单独确认」的远程/生产操作，本轮未执行。

## 4. 发布口径

- 版本：1.0.2（2026-12-11）。
- 定位：稳定性修复版；不新增翻译、OCR、双语导出等功能。
- 升级：从 1.0.1 覆盖安装，数据保留；WebDAV 明文密码首次启动自动迁移。
- 已知限制：Windows 安装包未签名，SmartScreen 会提示未知发布者。
