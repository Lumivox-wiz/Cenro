#!/usr/bin/env node
/**
 * CSS 护栏 —— Design System 2.0 的第一道约束。
 *
 * 为什么要有这个东西：`--r-card` 被引用了四个版本都没人定义，`--fs-18` 删了四年
 * 还有人用，`--shadow-card` 从来没存在过。这些都不会报错，只会静默降级成
 * 「直角 / 继承字号 / 没有阴影」——靠人眼在 12 本书的演示数据里发现，等于发现不了。
 *
 * 四条规则：
 *   1. error  var(--x) 的 --x 必须存在（CSS 定义、@property 注册、或 TS 运行时注入）
 *   2. error  token 层以外的文件不得出现 #hex（var() 兜底与 mask 除外）
 *   3. error  !important 只允许出现在 global.css 的 reduced-motion 块
 *   4. warn   断点只允许 767 / 768 / 1199 / 1200 / 560
 *
 * 退出码非 0 时 prebuild 会中断。跑法：npm run check:css
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const STYLE_DIR = path.join(ROOT, "src");
const TOKEN_FILES = new Set(["tokens.css", "themes.css", "global.css"]);
const BREAKPOINTS = new Set([767, 768, 1199, 1200, 560]);

/** 递归收集 src 下的 css / ts / tsx */
function walk(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walk(full, out);
    else if (/\.(css|ts|tsx)$/.test(entry.name)) out.push(full);
  }
  return out;
}

const files = walk(STYLE_DIR);
const cssFiles = files.filter((f) => f.endsWith(".css"));
const codeFiles = files.filter((f) => /\.tsx?$/.test(f));

const read = (f) => fs.readFileSync(f, "utf8");
const rel = (f) => path.relative(ROOT, f).replace(/\\/g, "/");
/** 去掉注释，但保留换行，行号才不会偏 */
const stripComments = (s) => s.replace(/\/\*[\s\S]*?\*\//g, (m) => m.replace(/[^\n]/g, " "));

const errors = [];
const warnings = [];

// ---------------------------------------------------------------- 变量表
const defined = new Map(); // name -> "file:line"
const runtime = new Set();

for (const f of cssFiles) {
  const src = stripComments(read(f));
  src.split("\n").forEach((line, i) => {
    const decl = line.match(/^\s*(--[a-zA-Z0-9-]+)\s*:/);
    if (decl && !defined.has(decl[1])) defined.set(decl[1], `${rel(f)}:${i + 1}`);
    const prop = line.match(/@property\s+(--[a-zA-Z0-9-]+)/);
    if (prop && !defined.has(prop[1])) defined.set(prop[1], `${rel(f)}:${i + 1} (@property)`);
  });
}

for (const f of codeFiles) {
  const src = read(f);
  for (const m of src.matchAll(/setProperty\(\s*["'`](--[a-zA-Z0-9-]+)["'`]/g)) runtime.add(m[1]);
  // style={{ "--p": ... }} / as React.CSSProperties 里的内联自定义属性
  for (const m of src.matchAll(/["'`](--[a-zA-Z0-9-]+)["'`]\s*:/g)) runtime.add(m[1]);
}

// 运行时变量名也算「有定义」，但必须是代码里真的写过，不能靠猜
const known = (name) => defined.has(name) || runtime.has(name);

// ---------------------------------------------------------------- 规则 1
/** 把 var(--x, 兜底) 整段挖掉再扫，避免把兜底里的 #hex 当成硬编码色 */
function stripVarCalls(text) {
  let prev;
  do {
    prev = text;
    text = text.replace(/var\(\s*--[a-zA-Z0-9-]+[^()]*?(?:\([^()]*\)[^()]*?)*\)/g, "VAR");
  } while (text !== prev);
  return text;
}

for (const f of [...cssFiles, ...codeFiles]) {
  const src = stripComments(read(f));
  src.split("\n").forEach((line, i) => {
    for (const m of line.matchAll(/var\(\s*(--[a-zA-Z0-9-]+)/g)) {
      const name = m[1];
      if (!known(name)) {
        errors.push({
          file: rel(f),
          line: i + 1,
          rule: "未定义变量",
          detail: `${name} 没有任何定义（CSS / @property / 运行时注入都没有）`,
        });
      }
    }
  });
}

// ---------------------------------------------------------------- 规则 2
for (const f of cssFiles) {
  if (TOKEN_FILES.has(path.basename(f))) continue;
  const src = stripComments(read(f));
  src.split("\n").forEach((line, i) => {
    // mask 需要不透明色，是 CSS 规范要求，不是设计值
    if (/^\s*(-webkit-)?mask/.test(line) || /^\s*--press-mask/.test(line)) return;
    const scan = stripVarCalls(line);
    for (const m of scan.matchAll(/#[0-9a-fA-F]{3,8}\b/g)) {
      errors.push({
        file: rel(f),
        line: i + 1,
        rule: "硬编码颜色",
        detail: `${m[0]} —— 改用语义 token，或写进 tokens.css`,
      });
    }
  });
}

// ---------------------------------------------------------------- 规则 3
for (const f of cssFiles) {
  if (path.basename(f) === "global.css") continue;
  const src = stripComments(read(f));
  src.split("\n").forEach((line, i) => {
    if (line.includes("!important")) {
      errors.push({ file: rel(f), line: i + 1, rule: "!important", detail: line.trim().slice(0, 60) });
    }
  });
}

// ---------------------------------------------------------------- 规则 4
for (const f of cssFiles) {
  const src = stripComments(read(f));
  src.split("\n").forEach((line, i) => {
    // 只看 @media 行：`max-width` 也是普通属性（列宽、格子宽），那不是断点
    if (!line.includes("@media")) return;
    for (const m of line.matchAll(/(?:max|min)-width:\s*(\d+)px/g)) {
      const px = Number(m[1]);
      if (!BREAKPOINTS.has(px)) {
        warnings.push({ file: rel(f), line: i + 1, rule: "一次性断点", detail: `${px}px` });
      }
    }
  });
}

// ---------------------------------------------------------------- 输出
const group = (list) => {
  const byRule = new Map();
  for (const item of list) {
    if (!byRule.has(item.rule)) byRule.set(item.rule, []);
    byRule.get(item.rule).push(item);
  }
  return byRule;
};

console.log(`check:css  扫描 ${cssFiles.length} 个样式文件、${codeFiles.length} 个 TS 文件`);
console.log(`           已定义变量 ${defined.size}，运行时注入 ${runtime.size}`);

if (warnings.length) {
  console.log("");
  for (const [rule, list] of group(warnings)) {
    console.log(`WARN  ${rule}（${list.length}）`);
    for (const w of list.slice(0, 12)) console.log(`        ${w.file}:${w.line}  ${w.detail}`);
    if (list.length > 12) console.log(`        …另有 ${list.length - 12} 处`);
  }
}

if (errors.length) {
  console.log("");
  for (const [rule, list] of group(errors)) {
    console.log(`ERROR ${rule}（${list.length}）`);
    for (const e of list) console.log(`        ${e.file}:${e.line}  ${e.detail}`);
  }
  console.log(`\n✗ ${errors.length} 处错误`);
  process.exit(1);
}

console.log(`\n✓ 0 处错误${warnings.length ? `，${warnings.length} 处提醒` : ""}`);
