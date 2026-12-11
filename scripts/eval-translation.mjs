#!/usr/bin/env node
/**
 * 翻译黄金集评估。
 *
 * 这个脚本**不是**应用的一部分：它直接请求 OpenAI 兼容端点，绕过 App 的
 * 译文缓存与任务引擎，只回答两件事——「翻出来是什么样」和「一次要多久」。
 *
 * 为什么提示词要在脚本里复刻一份：Rust 侧的 `build_prompt` 是唯一真源，
 * 但这里没有 Tauri 运行时可以调用它。**改官方提示词时必须同步改 SCENES /
 * STYLES**，否则评估的是另一份提示词，数据没有意义。
 *
 * 用法：
 *   node scripts/eval-translation.mjs --dry-run
 *   node scripts/eval-translation.mjs --endpoint http://127.0.0.1:11434/v1/chat/completions --model qwen2.5:7b
 *   node scripts/eval-translation.mjs --out translation-eval-report.md
 *
 * 环境变量：TRANSLATE_ENDPOINT / TRANSLATE_MODEL / TRANSLATE_API_KEY
 */

import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const DEFAULT_FIXTURE = fileURLToPath(new URL("./translation-golden.json", import.meta.url));

/** 与 src-tauri/src/translate.rs 的 build_prompt 保持一致 */
const SCENES = {
  bubble: "这些是漫画气泡里的短句，译文要口语、简短，一条就是一句，不要换行。",
  prose:
    "这些是书里的正文段落，译文要保持段落完整：不要合并相邻条目，不要把长句拆成多条，段落内部不要额外换行。",
  plain:
    "这些是文档里的文字（说明、脚注、表格项），以准确为先，保留原有的编号、列表符号与数字。",
};

function styleOf(target, mode) {
  switch (mode) {
    case "literal":
      return "风格：直译。以词句对应为准，宁可生硬也不改写；人名、地名、专有名词保留原文或在括号里夹注。";
    case "fluent":
      return `风格：通顺。以${target}的表达习惯为准，可以调整语序与断句；同一人物的称谓前后一致。`;
    case "literary":
      return "风格：文学。保留原文的节奏、语气与修辞，不同人物的口吻要能分辨；不要为了顺口丢掉细节。";
    default:
      throw new Error(`不认识的译文风格：${mode}`);
  }
}

function buildPrompt(items, target, kind, mode) {
  const scene = SCENES[kind];
  if (!scene) throw new Error(`不认识的内容场景：${kind}`);
  const body = items.map((s) => JSON.stringify(s)).join(",\n");
  return (
    `把下面 JSON 数组里的每一条翻译成${target}，保持条数、顺序完全一致。\n` +
    `只输出一个 JSON 字符串数组，不要任何解释、不要代码块标记。\n` +
    `${scene}\n` +
    `${styleOf(target, mode)}\n\n` +
    `[${body}]`
  );
}

function usage() {
  console.log(`翻译黄金集评估（直接请求 OpenAI 兼容端点，不经过 App 缓存）

用法：
  node scripts/eval-translation.mjs [选项]

选项：
  --fixture <path>   黄金集 JSON（默认 scripts/translation-golden.json）
  --endpoint <url>   完整的 /v1/chat/completions 地址
  --model <name>     模型名（默认 local）
  --target <lang>    默认目标语言（案例可覆盖，默认 简体中文）
  --kind <kind>      默认场景：prose | bubble | plain
  --mode <mode>      默认风格：literal | fluent | literary
  --api-key <key>    可选 Bearer
  --case <id>        只跑指定案例
  --timeout <ms>     单次请求超时（默认 90000）
  --out <file>       把 Markdown 报告写到文件；缺省打印到 stdout
  --dry-run          只打印提示词，不请求网络
  -h, --help         显示本帮助

环境变量：TRANSLATE_ENDPOINT / TRANSLATE_MODEL / TRANSLATE_API_KEY

示例：
  node scripts/eval-translation.mjs --dry-run
  node scripts/eval-translation.mjs --endpoint http://127.0.0.1:11434/v1/chat/completions --model qwen2.5:7b
  node scripts/eval-translation.mjs --out translation-eval-report.md`);
}

function parseArgs(argv) {
  const opts = {
    fixture: DEFAULT_FIXTURE,
    endpoint: process.env.TRANSLATE_ENDPOINT || "http://127.0.0.1:5001/v1/chat/completions",
    model: process.env.TRANSLATE_MODEL || "local",
    target: "简体中文",
    kind: "prose",
    mode: "fluent",
    apiKey: process.env.TRANSLATE_API_KEY || "",
    timeout: 90_000,
    out: null,
    caseId: null,
    dryRun: false,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "-h" || arg === "--help") {
      usage();
      process.exit(0);
    }
    if (arg === "--dry-run") {
      opts.dryRun = true;
      continue;
    }
    const [key, inline] = arg.split("=", 2);
    const take = () => (inline !== undefined ? inline : argv[++i]);
    switch (key) {
      case "--fixture":
        opts.fixture = take();
        break;
      case "--endpoint":
        opts.endpoint = take();
        break;
      case "--model":
        opts.model = take();
        break;
      case "--target":
        opts.target = take();
        break;
      case "--kind":
        opts.kind = take();
        break;
      case "--mode":
        opts.mode = take();
        break;
      case "--api-key":
        opts.apiKey = take();
        break;
      case "--case":
        opts.caseId = take();
        break;
      case "--timeout":
        opts.timeout = Number(take());
        break;
      case "--out":
        opts.out = take();
        break;
      default:
        throw new Error(`不认识的参数：${arg}（用 --help 看用法）`);
    }
  }

  if (!Number.isFinite(opts.timeout) || opts.timeout <= 0) {
    throw new Error("--timeout 必须是正整数毫秒");
  }
  if (!SCENES[opts.kind]) throw new Error(`--kind 只能是 ${Object.keys(SCENES).join(" / ")}`);
  if (!["literal", "fluent", "literary"].includes(opts.mode)) {
    throw new Error("--mode 只能是 literal / fluent / literary");
  }
  return opts;
}

function loadCases(path, onlyId) {
  const raw = readFileSync(path, "utf8");
  const data = JSON.parse(raw);
  if (!Array.isArray(data.cases) || data.cases.length === 0) {
    throw new Error(`${path} 里没有 cases 数组`);
  }
  const cases = data.cases.filter((c) => !onlyId || c.id === onlyId);
  if (cases.length === 0) throw new Error(`找不到案例：${onlyId}`);
  for (const c of cases) {
    if (!c.id || !Array.isArray(c.items) || c.items.length === 0) {
      throw new Error(`案例 ${c.id ?? "(无 id)"} 缺少 items`);
    }
  }
  return cases;
}

/** 与 Rust 的 parse_lines 同口径：JSON 成功就按数组用，失败才按行切。 */
function parseLines(raw, want) {
  const stripped = raw
    .trim()
    .replace(/^```(?:json)?\s*/i, "")
    .replace(/```$/, "")
    .trim();

  try {
    const arr = JSON.parse(stripped);
    if (Array.isArray(arr)) {
      return {
        values: arr.map((v) => (typeof v === "string" ? v : "")),
        fromJson: true,
        rawCount: arr.length,
        raw,
      };
    }
  } catch {
    /* 走按行兜底 */
  }

  const lines = raw
    .split(/\r?\n/)
    .map((line) => {
      let t = line.trim();
      t = t.replace(/^[0-9.、]+/, "").trim();
      t = t.replace(/^"+|"+$/g, "");
      return t;
    })
    .filter(Boolean);
  return { values: lines, fromJson: false, rawCount: lines.length, raw };
}

function padTo(values, want) {
  const out = values.slice(0, want);
  while (out.length < want) out.push("");
  return out;
}

function extractContent(json) {
  const content = json?.choices?.[0]?.message?.content;
  if (typeof content === "string") return content;
  if (Array.isArray(content)) {
    return content.map((part) => (typeof part?.text === "string" ? part.text : "")).join("");
  }
  if (typeof json?.completion === "string") return json.completion;
  return "";
}

async function runCase(opts, c) {
  const target = c.target || opts.target;
  const kind = c.kind || opts.kind;
  const mode = c.mode || opts.mode;
  const prompt = buildPrompt(c.items, target, kind, mode);

  const body = {
    model: opts.model,
    messages: [{ role: "user", content: prompt }],
    temperature: 0.2,
    stream: false,
  };
  const headers = { "Content-Type": "application/json; charset=utf-8" };
  if (opts.apiKey.trim()) headers.Authorization = `Bearer ${opts.apiKey.trim()}`;

  const started = performance.now();
  const resp = await fetch(opts.endpoint, {
    method: "POST",
    headers,
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(opts.timeout),
  });
  const elapsed = Math.round(performance.now() - started);
  const text = await resp.text();
  if (!resp.ok) {
    throw new Error(`HTTP ${resp.status}：${text.slice(0, 400)}`);
  }

  let json;
  try {
    json = JSON.parse(text);
  } catch (e) {
    throw new Error(`响应不是 JSON：${e instanceof Error ? e.message : String(e)}`);
  }
  const content = extractContent(json);
  if (!content.trim()) throw new Error("响应里没有文本");

  const parsed = parseLines(content, c.items.length);
  const translations = padTo(parsed.values, c.items.length);
  return {
    target,
    kind,
    mode,
    translations,
    elapsed,
    fromJson: parsed.fromJson,
    rawCount: parsed.rawCount,
    raw: parsed.raw,
    missing: translations.filter((t) => !t.trim()).length,
  };
}

function percentile(values, p) {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil(p * sorted.length) - 1));
  return sorted[idx];
}

function fence(text) {
  return "```text\n" + text.replace(/```/g, "'''") + "\n```";
}

function buildReport(opts, cases, results) {
  const ok = results.filter((r) => r.ok);
  const failed = results.filter((r) => !r.ok);
  const latencies = ok.map((r) => r.out.elapsed);
  const items = cases.reduce((n, c) => n + c.items.length, 0);
  const chars = cases.reduce((n, c) => n + c.items.join("").length, 0);

  const lines = [];
  lines.push("# 翻译黄金集评估");
  lines.push("");
  lines.push(`- 时间：${new Date().toISOString()}`);
  lines.push(`- 端点：\`${opts.endpoint}\``);
  lines.push(`- 模型：\`${opts.model}\``);
  lines.push(
    `- 默认目标 / 场景 / 风格：${opts.target} / ${opts.kind} / ${opts.mode}`,
  );
  lines.push(
    `- 样本：${cases.length} 个案例 / ${items} 条 / 请求 ${results.length} 次 / 失败 ${failed.length}`,
  );
  if (ok.length > 0) {
    lines.push(
      `- 单案例延迟：p50 ${percentile(latencies, 0.5)} ms / p95 ${percentile(latencies, 0.95)} ms / 总耗时 ${latencies.reduce((a, b) => a + b, 0)} ms`,
    );
  }
  lines.push(`- 字符数：${chars}`);
  lines.push("");
  lines.push(
    "> 提示词由本脚本复刻自 `src-tauri/src/translate.rs` 的 `build_prompt`；" +
      "改了官方提示词必须同步这里，否则评估的不是应用实际行为。",
  );
  lines.push("> 脚本直接请求端点，不经过 App 的译文缓存。");
  lines.push("");
  lines.push("## 汇总");
  lines.push("");
  lines.push("| 案例 | 目标 | 场景 | 风格 | 状态 | 延迟 | 条数 | 空译文 |");
  lines.push("|---|---|---|---|---|---:|---:|---:|");
  for (const r of results) {
    const c = r.case;
    const cols = [
      `\`${c.id}\``,
      r.ok ? r.out.target : c.target || opts.target,
      r.ok ? r.out.kind : c.kind || opts.kind,
      r.ok ? r.out.mode : c.mode || opts.mode,
      r.ok ? (r.out.fromJson ? "JSON" : "按行兜底") : "失败",
      r.ok ? `${r.out.elapsed} ms` : "—",
      String(c.items.length),
      r.ok ? String(r.out.missing) : "—",
    ];
    lines.push(`| ${cols.join(" | ")} |`);
  }
  lines.push("");

  for (const [index, r] of results.entries()) {
    const c = r.case;
    lines.push(`## ${index + 1}. \`${c.id}\` — ${c.label ?? ""}`);
    lines.push("");
    if (!r.ok) {
      lines.push(`**失败**：${r.error}`);
      lines.push("");
      continue;
    }
    lines.push(
      `- 目标：${r.out.target}；场景 / 风格：${r.out.kind} / ${r.out.mode}；延迟：${r.out.elapsed} ms`,
    );
    lines.push(
      `- 解析：${r.out.fromJson ? "JSON 数组" : "按行兜底"}（模型给出 ${r.out.rawCount} 条，需要 ${c.items.length} 条）；空译文：${r.out.missing}`,
    );
    if (c.expect) lines.push(`- 期望：${c.expect}`);
    lines.push("");
    for (let i = 0; i < c.items.length; i += 1) {
      lines.push(`### 第 ${i + 1} 条`);
      lines.push("");
      lines.push("原文：");
      lines.push(fence(c.items[i]));
      lines.push("");
      lines.push("译文：");
      lines.push(fence(r.out.translations[i] || "（空）"));
      lines.push("");
    }
    if (!r.out.fromJson || r.out.missing > 0) {
      lines.push("<details><summary>模型原始输出</summary>");
      lines.push("");
      lines.push(fence(r.out.raw.slice(0, 4000)));
      lines.push("");
      lines.push("</details>");
      lines.push("");
    }
    lines.push("人工评分：____ / 5");
    lines.push("");
  }

  lines.push("## 评分说明");
  lines.push("");
  lines.push("- 5：准确、自然、术语一致，可直接给读者看。");
  lines.push("- 4：意思准确，个别措辞别扭或术语不统一。");
  lines.push("- 3：能读懂，但有漏译、语序生硬或语气明显不对。");
  lines.push("- 2：多处错译或格式破坏（条数、段落、编号）。");
  lines.push("- 1：基本不可用。");
  lines.push("");
  return lines.join("\n");
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const cases = loadCases(opts.fixture, opts.caseId);

  if (opts.dryRun) {
    for (const c of cases) {
      const target = c.target || opts.target;
      const kind = c.kind || opts.kind;
      const mode = c.mode || opts.mode;
      console.log(`\n===== ${c.id}（${target} / ${kind} / ${mode}）=====\n`);
      console.log(buildPrompt(c.items, target, kind, mode));
    }
    return;
  }

  const results = [];
  for (const [index, c] of cases.entries()) {
    const label = `${index + 1}/${cases.length} ${c.id}`;
    process.stderr.write(`[eval] ${label} … `);
    try {
      const out = await runCase(opts, c);
      results.push({ case: c, ok: true, out });
      process.stderr.write(`ok ${out.elapsed} ms\n`);
    } catch (e) {
      const message = e instanceof Error ? e.message : String(e);
      results.push({ case: c, ok: false, error: message });
      process.stderr.write(`失败：${message}\n`);
    }
  }

  const report = buildReport(opts, cases, results);
  if (opts.out) {
    writeFileSync(opts.out, report, "utf8");
    process.stderr.write(`[eval] 报告已写入 ${opts.out}\n`);
  } else {
    process.stdout.write(report + "\n");
  }

  if (results.some((r) => !r.ok)) process.exitCode = 1;
}

main().catch((e) => {
  console.error(`[eval] ${e instanceof Error ? e.message : String(e)}`);
  process.exitCode = 1;
});
