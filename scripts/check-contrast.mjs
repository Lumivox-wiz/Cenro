#!/usr/bin/env node
/**
 * 对比度检查 —— 把「读得清」这件事写成可执行的断言。
 *
 * 为什么不用在线工具逐个点：token 一改，手工验过的数字就作废了，而没人会重跑一遍。
 * 这里直接读 tokens.css / themes.css 的实际值来计算，改值即验。
 *
 * 规则（WCAG 2.1）：正文 4.5:1，大字/非文字（边框、进度条、图标）3:1。
 * 覆盖：应用主题亮/暗 + 阅读区四套纸色。
 *
 * 跑法：npm run check:contrast
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const read = (p) => fs.readFileSync(path.join(ROOT, "src/styles", p), "utf8");
const strip = (s) => s.replace(/\/\*[\s\S]*?\*\//g, "");

/** 取某个选择器的声明块（按大括号配对，忽略注释） */
function block(src, selector) {
  const s = strip(src);
  const at = s.indexOf(selector);
  if (at < 0) return "";
  const open = s.indexOf("{", at);
  let depth = 0;
  for (let i = open; i < s.length; i++) {
    if (s[i] === "{") depth++;
    else if (s[i] === "}" && --depth === 0) return s.slice(open + 1, i);
  }
  return "";
}

function vars(src, selector) {
  const out = {};
  for (const m of block(src, selector).matchAll(/(--[a-zA-Z0-9-]+)\s*:\s*([^;]+);/g)) {
    out[m[1]] = m[2].trim();
  }
  return out;
}

/** 颜色解析：只处理 token 里实际出现的 #hex / rgb() / rgba() */
function parse(value) {
  const v = value.trim();
  let m = v.match(/^#([0-9a-fA-F]{6})$/);
  if (m) {
    const n = parseInt(m[1], 16);
    return { r: (n >> 16) & 255, g: (n >> 8) & 255, b: n & 255, a: 1 };
  }
  m = v.match(/^#([0-9a-fA-F]{3})$/);
  if (m) {
    const [r, g, b] = m[1].split("").map((c) => parseInt(c + c, 16));
    return { r, g, b, a: 1 };
  }
  m = v.match(/^rgba?\(([^)]+)\)$/);
  if (m) {
    const parts = m[1].split(",").map((x) => Number(x.trim()));
    return { r: parts[0], g: parts[1], b: parts[2], a: parts[3] ?? 1 };
  }
  return null;
}

/** 半透明前景压在底上：先按 alpha 合成，再算比值 */
function over(fg, bg) {
  if (fg.a >= 1) return fg;
  return {
    r: fg.r * fg.a + bg.r * (1 - fg.a),
    g: fg.g * fg.a + bg.g * (1 - fg.a),
    b: fg.b * fg.a + bg.b * (1 - fg.a),
    a: 1,
  };
}

const lum = (c) => {
  const f = (v) => {
    const x = v / 255;
    return x <= 0.03928 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * f(c.r) + 0.7152 * f(c.g) + 0.0722 * f(c.b);
};

const ratio = (a, b) => {
  const [hi, lo] = lum(a) > lum(b) ? [lum(a), lum(b)] : [lum(b), lum(a)];
  return (hi + 0.05) / (lo + 0.05);
};

const tokens = read("tokens.css");
const themes = read("themes.css");
const root = vars(tokens, ":root");
const light = vars(themes, '[data-theme="light"]');
const dark = root;
const lightAll = { ...root, ...light };

const readerThemes = {};
for (const name of ["light", "dark", "sepia", "oled"]) {
  readerThemes[name] = { ...lightAll, ...vars(themes, `[data-reader-theme="${name}"]`) };
}

/** [标签, 前景, 背景, 门槛] —— 前景可以是 rgba，会按 alpha 合成到背景上 */
const PAIRS = [
  ["正文 / 页面底", "--c-text-primary", "--c-bg-app", 4.5],
  ["正文 / 面板", "--c-text-primary", "--c-bg-surface", 4.5],
  ["次要文字 / 页面底", "--c-text-secondary", "--c-bg-app", 4.5],
  ["弱化文字 / 页面底", "--c-text-tertiary", "--c-bg-app", 4.5],
  ["弱化文字 / 面板", "--c-text-tertiary", "--c-bg-surface", 4.5],
  ["强调文字 / 面板", "--c-accent-text", "--c-bg-surface", 4.5],
  ["危险文字 / 页面底", "--c-danger", "--c-bg-app", 4.5],
  ["高亮标注文字 / 纸面", "--c-highlight-text", "--c-bg-reader", 4.5],
  ["强描边 / 页面底（非文字）", "--c-border-strong", "--c-bg-app", 3],
  ["强描边 / 面板（非文字）", "--c-border-strong", "--c-bg-surface", 3],
  ["强调色 / 页面底（非文字）", "--c-accent", "--c-bg-app", 3],
  ["正文 / 阅读纸面", "--c-reader-text", "--c-bg-reader", 4.5],
];

let failed = 0;
const rows = [];

function run(label, table) {
  const results = [];
  for (const [name, fgKey, bgKey, min] of PAIRS) {
    const bg = parse(table[bgKey] ?? "");
    let fg = parse(table[fgKey] ?? "");
    if (!bg || !fg) {
      results.push({ name, value: null, min, note: `${fgKey}/${bgKey} 解析失败` });
      continue;
    }
    fg = over(fg, bg);
    const r = ratio(fg, bg);
    results.push({ name, value: r, min, note: "" });
  }
  rows.push({ label, results });
}

run("应用 · 亮色", lightAll);
run("应用 · 暗色", dark);
for (const [name, table] of Object.entries(readerThemes)) {
  rows.push({
    label: `阅读纸 · ${name}`,
    results: [
      (() => {
        const bg = parse(table["--c-bg-reader"]);
        const fg = parse(table["--c-reader-text"]);
        const r = fg && bg ? ratio(fg, bg) : null;
        return { name: "正文 / 纸面", value: r, min: 4.5, note: "" };
      })(),
    ],
  });
}

console.log("对比度检查（WCAG 2.1 · 正文 4.5 · 非文字 3.0）\n");
console.log("| 场景 | 组合 | 实测 | 门槛 | 结论 |");
console.log("|---|---|---:|---:|---|");
for (const { label, results } of rows) {
  for (const r of results) {
    const ok = r.value != null && r.value >= r.min;
    if (!ok) failed++;
    const shown = r.value == null ? "—" : r.value.toFixed(2);
    console.log(`| ${label} | ${r.name} | ${shown} | ${r.min} | ${ok ? "通过" : "**不通过**"} |`);
  }
}

console.log("");
if (failed) {
  console.log(`✗ ${failed} 项未达标`);
  process.exit(1);
}
console.log("✓ 全部达标");
