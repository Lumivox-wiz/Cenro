/**
 * 版本号一致性检查。
 *
 * 发布面有四处在用版本号：package.json（前端注入）、tauri.conf.json（安装包与
 * 关于页）、Cargo.toml / Cargo.lock（Rust 包与备份 manifest）。Android 的
 * versionName 由 Tauri 从 tauri.conf.json 写进 tauri.properties，因此不单独存。
 *
 * 四处不一致时直接失败，避免「改了 package.json 忘了 Cargo」这种低级问题
 * 一路带到安装包里。
 */
import { readFileSync } from "node:fs";

const root = new URL("../", import.meta.url);
const read = (path) => readFileSync(new URL(path, root), "utf8");

const pkg = JSON.parse(read("package.json")).version;
const tauri = JSON.parse(read("src-tauri/tauri.conf.json")).version;

const cargo = read("src-tauri/Cargo.toml").match(/^version\s*=\s*"([^"]+)"/m)?.[1];
if (!cargo) throw new Error("src-tauri/Cargo.toml 里找不到 package.version");

const lock = read("src-tauri/Cargo.lock").match(
  /\[\[package\]\]\r?\nname\s*=\s*"cenro"\r?\nversion\s*=\s*"([^"]+)"/,
)?.[1];
if (!lock) throw new Error("src-tauri/Cargo.lock 里找不到 cenro 的版本");

const versions = { "package.json": pkg, "tauri.conf.json": tauri, "Cargo.toml": cargo, "Cargo.lock": lock };
const unique = new Set(Object.values(versions));

for (const [file, version] of Object.entries(versions)) {
  console.log(`${file}: ${version}`);
}

if (unique.size !== 1) {
  console.error(`\n版本号不一致：${[...unique].join(" / ")}`);
  process.exit(1);
}
