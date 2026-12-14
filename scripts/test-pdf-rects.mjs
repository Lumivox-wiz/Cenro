/**
 * PDF 选区矩形合并的单测。
 *
 * 项目没有引入测试框架（scripts 下一直是独立 Node 脚本，smoke 同款）。
 * 合并函数在 src/lib/pdfHighlightRects.ts，这里用项目自带的 typescript 现场转译，
 * 再以 data URL 导入，不依赖 Node 的 TypeScript 实验特性。
 */
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import ts from "typescript";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const source = readFileSync(join(root, "src", "lib", "pdfHighlightRects.ts"), "utf8");
const js = ts.transpileModule(source, {
  compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2020 },
  fileName: "pdfHighlightRects.ts",
}).outputText;
const mod = await import(`data:text/javascript;base64,${Buffer.from(js, "utf8").toString("base64")}`);
const { mergeSelectionRects, dedupeRects, PDF_RECT_MERGE } = mod;

const out = [];
const check = (name, ok, detail = "") => out.push({ name, ok: !!ok, detail });
const rect = (left, top, right, bottom) => ({ left, top, right, bottom });
const eq = (a, b, eps = 0.51) => Math.abs(a - b) <= eps;

// 1. 同行合并：三个 span，间隙 0.4H（正文字距），应成一条
{
  const H = 12;
  const merged = mergeSelectionRects([
    rect(100, 200, 150, 200 + H),
    rect(150 + 0.4 * H, 200, 220 + 0.4 * H, 200 + H),
    rect(220 + 0.8 * H, 200, 300 + 0.8 * H, 200 + H),
  ]);
  check("同行合并为一条", merged.length === 1, `got ${merged.length}`);
  if (merged.length === 1) {
    const m = merged[0];
    check("同行左右取边界", eq(m.left, 100) && eq(m.right, 300 + 0.8 * H), `${m.left}..${m.right}`);
    check("同行高度=中位行高", eq(m.bottom - m.top, H), `${m.bottom - m.top}`);
  }
}

// 2. 完全重复去重；部分重叠必须保留
{
  const r = rect(10, 10, 100, 22);
  const merged = mergeSelectionRects([r, { ...r }, { ...r, left: r.left + 0.2 }]);
  check("完全重复去重", merged.length === 1, `got ${merged.length}`);
  const kept = dedupeRects([r, { ...r, right: r.right + 5 }]);
  check("部分重叠不误删", kept.length === 2, `got ${kept.length}`);
}

// 3. 双栏分段：同一行两组文字，间隙 3H
{
  const H = 12;
  const merged = mergeSelectionRects([
    rect(100, 300, 200, 300 + H),
    rect(200 + 3 * H, 300, 320 + 3 * H, 300 + H),
  ]);
  check("双栏间隙分段", merged.length === 2, `got ${merged.length}`);
  if (merged.length === 2) {
    check("双栏左段右边界", eq(merged[0].right, 200), `${merged[0].right}`);
    check("双栏右段左边界", eq(merged[1].left, 200 + 3 * H), `${merged[1].left}`);
  }
}

// 4. 相邻行隔离：垂直不重叠
{
  const H = 12;
  const merged = mergeSelectionRects([
    rect(100, 100, 300, 100 + H),
    rect(100, 100 + H + 4, 300, 100 + 2 * H + 4),
  ]);
  check("相邻行不合并", merged.length === 2, `got ${merged.length}`);
}

// 5. 异常尺寸：一行里混一个三倍高的矩形，行高仍取中位
{
  const H = 12;
  const merged = mergeSelectionRects([
    rect(100, 200, 160, 200 + H),
    rect(160, 200, 240, 200 + H),
    rect(240, 194, 300, 194 + 3 * H),
  ]);
  check("异常高度仍归为一行", merged.length === 1, `got ${merged.length}`);
  if (merged.length === 1) {
    check("行高取中位数", eq(merged[0].bottom - merged[0].top, H), `${merged[0].bottom - merged[0].top}`);
  }
}

// 6. 空输入 / 退化输入
check("空输入返回空", mergeSelectionRects([]).length === 0);
check(
  "零尺寸被丢弃",
  mergeSelectionRects([rect(10, 10, 10, 22), rect(10, 10, 100, 10)]).length === 0,
);

// 7. 阈值集中定义
check(
  "阈值集中定义",
  typeof PDF_RECT_MERGE.columnGapFactor === "number" &&
    typeof PDF_RECT_MERGE.duplicateEps === "number" &&
    typeof PDF_RECT_MERGE.lineOverlapRatio === "number",
);

let failed = 0;
for (const row of out) {
  if (!row.ok) failed += 1;
  console.log(`${row.ok ? "✓" : "✗"} ${row.name}${row.detail ? "  " + row.detail : ""}`);
}
console.log(failed === 0 ? `\n全部通过（${out.length} 项）` : `\n失败 ${failed} / ${out.length} 项`);
process.exit(failed === 0 ? 0 : 1);
