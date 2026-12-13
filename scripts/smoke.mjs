/**
 * 冒烟自检：用 dev server 的假后端把每个阅读器与主要交互跑一遍，缺一样就报红。
 *
 * 用法（先 `npm run dev`，另开一个终端）：
 *   node scripts/smoke.mjs               # 默认 http://localhost:1420/
 *   node scripts/smoke.mjs http://localhost:1420/
 *
 * 为什么要有它：devMock 补齐了 PDF / OFD / DOCX / XLSX / 漫画的假实现之后，
 * 这些阅读器才第一次能在浏览器里跑起来。此前它们只有真机验证，
 * 改一行公共代码就得手动点一遍；现在一条命令覆盖。
 *
 * 退出码：全部通过 0，有任何一项失败 1。
 */
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const BROWSER_CANDIDATES = [
  process.env.CENRO_SMOKE_BROWSER,
  "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
  "C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe",
  "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
  "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
].filter(Boolean);
const EDGE = BROWSER_CANDIDATES.find((p) => existsSync(p));
if (!EDGE) {
  console.error("找不到 Edge / Chrome；可用 CENRO_SMOKE_BROWSER 指定路径");
  process.exit(2);
}
const URL_BASE = process.argv[2] ?? "http://localhost:1420/";
const PORT = 9334;
const profile = mkdtempSync(join(tmpdir(), "cenro-smoke-"));

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const edge = spawn(
  EDGE,
  [
    "--headless=new",
    `--remote-debugging-port=${PORT}`,
    `--user-data-dir=${profile}`,
    "--window-size=1440,900",
    "--hide-scrollbars",
    "--no-first-run",
    "--disable-gpu",
    "about:blank",
  ],
  { stdio: "ignore" },
);

async function findPage() {
  for (let i = 0; i < 40; i += 1) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json();
      const page = list.find((t) => t.type === "page");
      if (page) return page;
    } catch {
      /* Edge 还没起来 */
    }
    await sleep(250);
  }
  throw new Error("Edge 没起来");
}

const page = await findPage();
const ws = new WebSocket(page.webSocketDebuggerUrl);
await new Promise((r) => ws.addEventListener("open", r, { once: true }));

let seq = 0;
const pending = new Map();
/* 页面侧的异常与告警：崩溃时这些信息比 CDP 抛出的堆栈更接近真实原因 */
const pageIssues = [];
const addPageIssue = (line) => {
  const text = String(line || "").trim();
  if (!text) return;
  if (pageIssues[pageIssues.length - 1] === text) return;
  if (pageIssues.length < 40) pageIssues.push(text);
};
ws.addEventListener("message", (ev) => {
  const msg = JSON.parse(ev.data);
  if (msg.method === "Runtime.exceptionThrown") {
    const d = msg.params.exceptionDetails;
    addPageIssue("EXCEPTION  " + String(d.exception?.description || d.text || "").split("\n")[0].slice(0, 220));
  } else if (msg.method === "Log.entryAdded") {
    const e = msg.params.entry;
    if (e.level === "error" || e.level === "warning") {
      addPageIssue(e.level.toUpperCase() + "  " + String(e.text || "").slice(0, 220));
    }
  } else if (msg.method === "Runtime.consoleAPICalled") {
    const type = msg.params.type;
    const text = (msg.params.args || []).map((a) => a.value ?? a.description ?? "").join(" ");
    if (type === "error" || type === "warning") {
      addPageIssue(type.toUpperCase() + "  " + text.slice(0, 220));
    } else if ((type === "log" || type === "info") && text.includes("[vite]")) {
      addPageIssue("VITE  " + text.slice(0, 160));
    }
  }
  if (msg.id && pending.has(msg.id)) {
    pending.get(msg.id)(msg);
    pending.delete(msg.id);
  }
});
function printPageIssues() {
  if (!pageIssues.length) return;
  console.log(`\n页面异常 / 控制台错误（${pageIssues.length}）：`);
  for (const line of pageIssues) console.log("  " + line);
}
const send = (method, params = {}) =>
  new Promise((resolve) => {
    const id = ++seq;
    pending.set(id, resolve);
    ws.send(JSON.stringify({ id, method, params }));
  });

async function evaluate(expression) {
  const res = await send("Runtime.evaluate", {
    expression,
    awaitPromise: true,
    returnByValue: true,
    timeout: 120000,
  });
  if (res.result?.exceptionDetails) {
    throw new Error(res.result.exceptionDetails.exception?.description ?? "页面脚本抛错");
  }
  return res.result?.result?.value;
}

await send("Page.enable");
await send("Runtime.enable");
await send("Log.enable");
await send("Emulation.setFocusEmulationEnabled", { enabled: true });
await send("Page.bringToFront");
await send("Page.navigate", { url: URL_BASE });
await sleep(2500);

/* 页面里跑的一段：全部断言都在这里，宿主只负责收发 */
const SCRIPT = String.raw`(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  /** 轮询等待页面就绪：固定 sleep 在机器忙时会把「还没加载完」误判成失败 */
  const waitFor = async (fn, ms = 8000) => {
    const t0 = Date.now();
    while (Date.now() - t0 < ms) {
      const v = fn();
      if (v) return v;
      await sleep(80);
    }
    return null;
  };
  const out = [];
  const check = (name, ok, detail) => out.push({ name, ok: !!ok, detail: detail ?? "" });
  /* 宿主每 1.5s 轮询这个数组做增量输出：崩了也能看到前文 */
  globalThis.__smokeOut = out;
  const prefs = () => JSON.parse(localStorage.getItem("reader.prefs.v1") || "{}");
  const setRange = (el, value) => {
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
    setter.call(el, value);
    el.dispatchEvent(new Event("input", { bubbles: true }));
  };
  const clickButton = (text) =>
    [...document.querySelectorAll("button")].find((b) => (b.textContent || "").trim() === text)?.click();
  const clickItem = async (label) => {
    [...document.querySelectorAll(".settings-item")]
      .find((i) => i.querySelector(".settings-item-label")?.textContent === label)
      ?.click();
    await sleep(450);
  };

  const shelf = () => document.querySelectorAll(".book-card").length;
  /* 崩溃时用这段状态判断是「应用空白」还是「停在阅读器里没回去」 */
  const snapshot = () => {
    const topbar = document.querySelector(".reader-topbar");
    const root = document.getElementById("root");
    let badRes = 0;
    try {
      badRes = performance
        .getEntriesByType("resource")
        .filter((entry) => entry.responseStatus >= 400).length;
    } catch {
      /* 老内核没有 responseStatus */
    }
    return [
      "href=" + location.href,
      "title=" + (document.title || "无"),
      "ready=" + document.readyState,
      "root-children=" + (root ? root.childElementCount : -1),
      "books=" + document.querySelectorAll(".book-card").length,
      "reader-shell=" + (document.querySelector(".reader-shell") ? "有" : "无"),
      "topbar=" + (topbar ? (topbar.getAttribute("data-hidden") === "true" ? "收起" : "显示") : "无"),
      "back-btn=" + (document.querySelector('.reader-topbar button[aria-label="返回书架"]') ? "有" : "无"),
      "error=" + (document.querySelector(".reader-error")?.textContent?.trim().slice(0, 40) || "无"),
      "bad-res=" + badRes,
      "body=" + (document.body?.innerText || "").replace(/\s+/g, " ").slice(0, 60),
    ].join("；");
  };
  globalThis.__smokeSnapshot = snapshot;
  const back = async () => {
    document.querySelector('.reader-topbar button[aria-label="返回书架"]')?.click();
    // 书架渲染要时间：CI 机器慢，固定 sleep 会把「还没回来」当成「已经回来」
    const ok = await waitFor(() => document.querySelectorAll(".book-card").length > 0, 5000);
    if (!ok) {
      check("返回书架", false, "5s 内书架没出现｜" + snapshot());
      return false;
    }
    await sleep(700);
    return true;
  };
  const open = async (title) => {
    const card = await waitFor(
      () => [...document.querySelectorAll(".book-card")].find((el) => (el.textContent || "").includes(title)),
      4000,
    );
    if (!card) return null;
    card.querySelector(".card-target").click();
    await waitFor(() => document.querySelector(".reader-shell"), 4000);
    // 正文 / 画布 / 图片任一就绪即可：不同格式的加载路径不同（PDF 还要等文本层）
    await waitFor(() => {
      const shell = document.querySelector(".reader-shell");
      if (!shell) return false;
      const chars = document.querySelector(".reader-text")?.textContent?.length ?? 0;
      if (chars > 0) return true;
      if (shell.querySelector("canvas")) return true;
      if (shell.querySelector("svg")) return true;
      return [...shell.querySelectorAll("img")].some((i) => i.naturalWidth > 0);
    }, 8000);
    await sleep(300);
    const shell = document.querySelector(".reader-shell");
    return {
      shell,
      chars: document.querySelector(".reader-text")?.textContent?.length ?? 0,
      canvas: shell?.querySelectorAll("canvas").length ?? 0,
      svg: shell?.querySelectorAll("svg").length ?? 0,
      img: [...(shell?.querySelectorAll("img") ?? [])].filter((i) => i.naturalWidth > 0).length,
      indicator: document.querySelector(".reader-page-indicator")?.textContent ?? "",
      error: document.querySelector(".reader-error")?.textContent ?? "",
    };
  };

  // ---- 书架 ----
  // CI 机器慢，先给应用启动留时间；没起来时把整页状态打出来
  const booted = await waitFor(() => document.querySelector(".book-card"), 20000);
  if (!booted) check("应用启动", false, snapshot());
  check("书架渲染", shelf() > 0, shelf() + " 本");
  check(
    "分类计数",
    document.querySelectorAll(".side-panel[aria-label='按格式筛选'] .sidebar-item").length >= 5,
    "",
  );

  // ---- 六种阅读器 ----
  const cases = [
    ["TXT", "雪国列车", (r) => r.chars > 1000, "正文"],
    ["MD", "无名手记", (r) => r.chars > 20, "正文"],
    ["DOCX", "夜航船", (r) => r.chars > 20, "正文"],
    ["XLSX", "季度数据汇总", (r) => r.chars > 10, "正文"],
    ["EPUB", "长夜将尽", (r) => r.chars > 20, "正文"],
    ["PDF", "建筑十书", (r) => r.canvas > 0, "canvas 页"],
    ["OFD", "公文格式", (r) => r.svg > 0, "SVG 页"],
    ["漫画", "読切短編集", (r) => r.img > 0, "图片页"],
  ];
  for (const [label, title, judge, detail] of cases) {
    const r = await open(title);
    if (!r) { check(label, false, "书架里没找到" + title); continue; }
    check(label + " 阅读器", judge(r) && !r.error, detail + (r.error ? "｜" + r.error.slice(0, 30) : ""));
    await back();
  }

  // ---- 正文内嵌译文：对照 / 替换都不能改动划线用的原文坐标 ----
  {
    await open("长夜将尽");
    // 与 highlight.ts 同一口径：译文节点不进原文长度
    const srcLen = () => {
      const root = document.querySelector(".reader-text");
      if (!root) return 0;
      const w = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
        acceptNode: (n) => {
          let el = n.parentElement;
          while (el) {
            if (el.dataset?.inlineTranslation !== undefined) return NodeFilter.FILTER_REJECT;
            el = el.parentElement;
          }
          return NodeFilter.FILTER_ACCEPT;
        },
      });
      let n = 0;
      for (let t = w.nextNode(); t; t = w.nextNode()) n += t.data.length;
      return n;
    };
    const base = srcLen();
    const toggle = document.querySelector('[aria-label="正文译文"]');
    check("正文译文开关", !!toggle && toggle.querySelectorAll("button").length === 3);
    if (toggle) {
      const buttons = [...toggle.querySelectorAll("button")];
      buttons[1].click();
      await waitFor(() => document.querySelectorAll("[data-inline-translation]").length >= 2, 4000);
      const inline = document.querySelectorAll("[data-inline-translation]").length;
      check("段内译文出现", inline >= 2, inline + " 段");
      check("对照不改原文坐标", srcLen() === base, base + " -> " + srcLen());
      buttons[2].click();
      await waitFor(() => document.querySelectorAll("[data-inline-source]").length > 0, 4000);
      check(
        "替换只藏原文不改坐标",
        document.querySelectorAll("[data-inline-source]").length > 0 && srcLen() === base,
      );
      buttons[0].click();
      await waitFor(() => document.querySelectorAll("[data-inline-translation]").length === 0, 3000);
      check(
        "切回原文清干净",
        document.querySelectorAll("[data-inline-translation]").length === 0 && srcLen() === base,
      );
    }
    await back();
  }

  // ---- HTML 族（MD）：翻译入口 + 正文内嵌（与 EPUB 共用同一套块规则） ----
  {
    await open("无名手记");
    const entry = document.querySelector('.reader-topbar button[aria-label="翻译本章"]');
    check("HTML 族翻译入口", !!entry, entry ? "" : "找不到翻译按钮");
    const toggle = document.querySelector('[aria-label="正文译文"]');
    if (toggle) {
      const buttons = [...toggle.querySelectorAll("button")];
      buttons[1].click();
      await waitFor(() => document.querySelectorAll("[data-inline-translation]").length >= 2, 4000);
      const inline = document.querySelectorAll("[data-inline-translation]").length;
      check("HTML 族段内译文", inline >= 2, inline + " 段");
      buttons[0].click();
      await waitFor(() => document.querySelectorAll("[data-inline-translation]").length === 0, 3000);
    } else {
      check("HTML 族段内译文", false, "没有译文开关");
    }
    await back();
  }

  // ---- DOCX（分页模式）：翻译入口 + 段内译文（表格单元格也算块） ----
  {
    await open("夜航船·校注本");
    const entry = document.querySelector('.reader-topbar button[aria-label="翻译本章"]');
    check("DOCX 翻译入口", !!entry, entry ? "" : "找不到翻译按钮");
    const toggle = document.querySelector('[aria-label="正文译文"]');
    if (toggle) {
      const buttons = [...toggle.querySelectorAll("button")];
      buttons[1].click();
      await waitFor(() => document.querySelectorAll("[data-inline-translation]").length >= 2, 4000);
      const inline = document.querySelectorAll("[data-inline-translation]").length;
      check("DOCX 段内译文（含表格）", inline >= 2, inline + " 段");
      buttons[0].click();
      await waitFor(() => document.querySelectorAll("[data-inline-translation]").length === 0, 3000);
    } else {
      check("DOCX 段内译文（含表格）", false, "没有译文开关");
    }
    await back();
  }

  // ---- 标注：书签 + 划词高亮 ----
  const pick = (root, from, to) => {
    const w = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    let acc = 0, sn = null, so = 0, en = null, eo = 0;
    for (let n = w.nextNode(); n; n = w.nextNode()) {
      const next = acc + n.length;
      if (!sn && from < next) { sn = n; so = from - acc; }
      if (!en && to <= next) { en = n; eo = to - acc; break; }
      acc = next;
    }
    const range = document.createRange();
    range.setStart(sn, so);
    range.setEnd(en, eo);
    return range;
  };

  await open("雪国列车");
  document.querySelector('.reader-topbar button[aria-label="标注"]')?.click();
  await sleep(500);
  document.querySelector(".extras-add")?.click();
  await sleep(700);
  const bookmarkRows = document.querySelectorAll(".annotation-row").length;

  document.querySelector('.toc .drawer-head button[aria-label="关闭"]')?.click();
  await sleep(400);
  const root = await waitFor(() => {
    const el = document.querySelector(".reader-text");
    return el && (el.textContent || "").length > 160 ? el : null;
  }, 6000);
  if (root) {
    const sel = window.getSelection();
    sel.removeAllRanges();
    sel.addRange(pick(root, 100, 160));
    document.dispatchEvent(new Event("selectionchange"));
    await waitFor(() => document.querySelector(".sel-bar .sel-btn"), 2000);
    [...document.querySelectorAll(".sel-bar .sel-btn")].find((b) => b.textContent.includes("高亮"))?.click();
    await waitFor(() => document.querySelector("mark[data-hl]"), 4000);
  }

  document.querySelector('.reader-topbar button[aria-label="标注"]')?.click();
  await sleep(900);
  check("书签落库", bookmarkRows === 1, bookmarkRows + " 行");
  check("划词高亮", document.querySelectorAll("mark[data-hl]").length > 0, "页内标记");
  check("面板两类并存", document.querySelectorAll(".annotation-row").length === 2, "");
  check(
    "面板顶栏按钮",
    ["导入标注", "导出标注", "关闭"].every((l) =>
      document.querySelector('.toc .drawer-head button[aria-label="' + l + '"]'),
    ),
    "",
  );
  await back();

  // ---- PDF 标注：选中文本层的一段字，划一条线 ----
  const pdfOpened = await open("建筑十书");
  const pdfSpan = pdfOpened
    ? await waitFor(() => document.querySelector(".pdf-text-layer span"), 8000)
    : null;
  if (pdfSpan && pdfSpan.firstChild) {
    const range = document.createRange();
    range.setStart(pdfSpan.firstChild, 0);
    range.setEnd(pdfSpan.firstChild, Math.min(6, pdfSpan.firstChild.length));
    const s2 = window.getSelection();
    s2.removeAllRanges();
    s2.addRange(range);
    document.dispatchEvent(new Event("selectionchange"));
    await sleep(450);
    [...document.querySelectorAll(".sel-bar .sel-btn")].find((b) => b.textContent.includes("高亮"))?.click();
    await sleep(900);
  }
  check(
    "PDF 文本层",
    !!pdfSpan,
    pdfSpan
      ? "可选中的文字层"
      : pdfOpened
        ? "阅读器已打开，但 8s 内没有文本层 span"
        : "没打开：书架里找不到「建筑十书」或阅读器未挂载",
  );
  check("PDF 划词落库", document.querySelectorAll(".pdf-hl").length > 0, "页内划线");

  // ---- PDF 点左右翻页 ----
  // 1.0 加的文本层盖在原来的透明热区之上，把翻页点没了；这里钉住它，别再回退。
  window.getSelection()?.removeAllRanges();
  await sleep(150);
  const pdfStage = document.querySelector(".pdf-stage");
  const pdfBox = pdfStage ? pdfStage.getBoundingClientRect() : null;
  check(
    "PDF 舞台",
    !!pdfStage,
    pdfStage
      ? ""
      : document.querySelector(".reader-shell")
        ? "有阅读器壳但没有 .pdf-stage（视图未挂载）"
        : "阅读器未打开",
  );
  const pageText = () =>
    document.querySelector(".reader-page-indicator")?.textContent?.trim() ?? "";
  const tapAt = async (ratio) => {
    if (!pdfBox) return pageText();
    const x = pdfBox.left + pdfBox.width * ratio;
    const y = pdfBox.top + pdfBox.height * 0.5;
    pdfStage.dispatchEvent(
      new PointerEvent("pointerdown", { bubbles: true, clientX: x, clientY: y, pointerId: 7 }),
    );
    await sleep(50);
    pdfStage.dispatchEvent(
      new PointerEvent("pointerup", { bubbles: true, clientX: x, clientY: y, pointerId: 7 }),
    );
    pdfStage.dispatchEvent(new MouseEvent("click", { bubbles: true, clientX: x, clientY: y }));
    await sleep(450);
    return pageText();
  };
  if (pdfBox) {
    const pdfStart = pageText();
    const pdfRight = await tapAt(0.92);
    const pdfLeft = await tapAt(0.08);
    check("PDF 点右侧翻页", pdfRight !== pdfStart, pdfStart + " → " + pdfRight);
    check("PDF 点左侧回翻", pdfLeft === pdfStart, pdfRight + " → " + pdfLeft);
  } else {
    // 舞台没渲染出来时只记录失败并继续，不让后续检查因为一个 null 全部丢失
    check("PDF 点右侧翻页", false, "未找到 .pdf-stage，跳过");
    check("PDF 点左侧回翻", false, "未找到 .pdf-stage，跳过");
  }
  await back();

  // ---- 标签 ----
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
  const card = document.querySelectorAll(".book-card")[0];
  const rect = card.querySelector(".card-target").getBoundingClientRect();
  card.querySelector(".card-target").dispatchEvent(
    new MouseEvent("contextmenu", { bubbles: true, clientX: rect.left + 20, clientY: rect.top + 20 }),
  );
  await sleep(300);
  [...document.querySelectorAll(".book-menu button")].find((b) => b.textContent.includes("标签"))?.click();
  await sleep(400);
  const input = document.querySelector(".dialog input.input");
  input.focus();
  setter.call(input, "冒烟");
  input.dispatchEvent(new Event("input", { bubbles: true }));
  await sleep(150);
  input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
  await sleep(250);
  [...document.querySelectorAll(".dialog button")].find((b) => b.textContent.trim() === "保存")?.click();
  await sleep(800);
  check(
    "标签保存与侧栏",
    [...document.querySelectorAll(".side-panel[aria-label='按标签筛选'] .sidebar-item")].some((b) =>
      b.textContent.includes("冒烟"),
    ),
    "",
  );

  // ---- 批量 ----
  document.querySelector('button[aria-label="多选"]')?.click();
  await sleep(300);
  document.querySelectorAll(".book-card .card-target")[0]?.click();
  await sleep(400);
  const bar = document.querySelector(".selection-bar")?.innerText ?? "";
  check("批量操作条", bar.includes("导出文件") && bar.includes("移入隐私书架"), bar.replace(/\n/g, " ").slice(0, 40));
  document.querySelector('.selection-bar button[aria-label="退出多选"]')?.click();
  await sleep(300);

  // ---- 设置八页 ----
  document.querySelector('button[aria-label="打开设置"]')?.click();
  await sleep(600);
  const labels = [...document.querySelectorAll(".settings-item .settings-item-label")].map((e) => e.textContent);
  let rendered = 0;
  for (const label of labels) {
    [...document.querySelectorAll(".settings-item")]
      .find((i) => i.querySelector(".settings-item-label")?.textContent === label)
      ?.click();
    await sleep(450);
    if ((document.querySelector(".drawer-body")?.innerText ?? "").length > 80) rendered += 1;
    document.querySelector(".drawer-crumb")?.click();
    await sleep(300);
  }
  check("设置八页", rendered === labels.length, rendered + "/" + labels.length);

  // ---- 翻译页：并发上限可选 1–4 ----
  [...document.querySelectorAll(".settings-item")]
    .find((i) => (i.textContent || "").includes("翻译"))
    ?.click();
  await sleep(500);
  const conc = document.querySelector("#tr-concurrency");
  check(
    "翻译并发设置",
    !!conc && conc.options.length === 4,
    conc ? conc.options.length + " 档" : "没有控件",
  );
  document.querySelector(".drawer-crumb")?.click();
  await sleep(300);

  const firstItem = document.querySelector(".settings-item");
  check(
    "设置首页行高 48px",
    !!firstItem && Math.round(firstItem.getBoundingClientRect().height) === 48,
    firstItem ? String(Math.round(firstItem.getBoundingClientRect().height)) : "",
  );
  check("品牌名不暴露隐私手势", !document.querySelector(".topbar-brand")?.hasAttribute("title"));

  // ---- WebDAV 表单：明文地址要警告，密码框不能回显已存密码 ----
  [...document.querySelectorAll(".settings-item")]
    .find((i) => (i.textContent || "").includes("备份"))
    ?.click();
  await sleep(700);
  const davUrl = document.querySelector("#dav-url");
  const davPass = document.querySelector("#dav-pass");
  check("备份页 WebDAV 表单", !!davUrl && !!davPass);
  check("WebDAV 密码不回显", !davPass || davPass.value === "");
  if (davUrl) {
    const setInput = (el, v) => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
      setter.call(el, v);
      el.dispatchEvent(new Event("input", { bubbles: true }));
    };
    setInput(davUrl, "http://dav.example.com/dav");
    await sleep(400);
    const warn = document.querySelector(".backup-warn");
    check(
      "WebDAV 明文地址警告",
      !!warn && (warn.textContent || "").includes("https://"),
      (warn?.textContent ?? "").slice(0, 20),
    );
    setInput(davUrl, "https://dav.example.com/dav");
    await sleep(400);
    check("WebDAV HTTPS 不再警告", !document.querySelector(".backup-warn"));
  }
  document.querySelector(".drawer-crumb")?.click();
  await sleep(300);
  document.querySelector('button[aria-label="关闭设置"]')?.click();
  await sleep(300);

  // ---- 阅读器首帧控制栏（P0-02） ----
  await open("雪国列车");
  const topbar = document.querySelector(".reader-topbar");
  const stage = document.querySelector(".reader-stage");
  check(
    "TXT 首帧显示顶栏",
    !!topbar && topbar.getAttribute("data-hidden") !== "true" &&
      (document.querySelector(".reader-book-title")?.textContent || "").includes("雪国列车"),
  );
  await sleep(3400);
  check("首帧静置不自动隐藏", topbar?.getAttribute("data-hidden") !== "true");
  const padOf = () => {
    if (!stage) return "";
    const s = getComputedStyle(stage);
    return s.paddingTop + "/" + s.paddingBottom;
  };
  const padBefore = padOf();
  document.querySelector(".reader-shell")?.dispatchEvent(
    new WheelEvent("wheel", { bubbles: true, deltaY: 20 }),
  );
  await sleep(3400);
  check("首次操作后 3 秒收起", topbar?.getAttribute("data-hidden") === "true");
  check("收起不改变正文让位", padBefore === padOf(), padBefore + " → " + padOf());
  stage?.dispatchEvent(
    new MouseEvent("click", { bubbles: true, clientX: innerWidth / 2, clientY: innerHeight / 2 }),
  );
  await sleep(300);
  check("再次操作重新显示", topbar?.getAttribute("data-hidden") !== "true");
  await sleep(3400);
  check("再次操作后重新计时", topbar?.getAttribute("data-hidden") === "true");
  await back();

  // ---- 设置恢复默认（P0-03） ----
  document.querySelector('button[aria-label="打开设置"]')?.click();
  await sleep(500);
  await clickItem("阅读");
  const sizeBlock = [...document.querySelectorAll(".setting-block")].find(
    (b) => b.querySelector(".field-label")?.textContent === "正文字号",
  );
  const sizeRange = sizeBlock?.querySelector("input.slider");
  if (sizeRange) setRange(sizeRange, "24");
  await sleep(400);
  check("阅读设置可修改", prefs().readerFontSize === 24, String(prefs().readerFontSize));
  clickButton("恢复本页默认");
  await sleep(400);
  document.querySelector(".dialog .btn-primary")?.click();
  await sleep(500);
  const pAfter = prefs();
  check(
    "恢复本页默认恢复全部阅读项",
    pAfter.readerFontSize === 18 &&
      pAfter.readerFont === "serif" &&
      pAfter.readerParaGap === 0.9 &&
      pAfter.readerMargin === 0 &&
      pAfter.spreadMode === "auto" &&
      pAfter.pdfMode === "auto" &&
      pAfter.spreadCover === "center" &&
      pAfter.comicDirHint === true,
    JSON.stringify({
      size: pAfter.readerFontSize,
      font: pAfter.readerFont,
      gap: pAfter.readerParaGap,
      margin: pAfter.readerMargin,
    }),
  );

  document.querySelector(".drawer-crumb")?.click();
  await sleep(300);
  await clickItem("主题");
  clickButton("液态玻璃");
  await sleep(300);
  check("主题材质可修改", prefs().material === "liquid", String(prefs().material));
  const safeBlock = [...document.querySelectorAll(".setting-block")].find(
    (b) => b.querySelector(".field-label")?.textContent === "顶部安全区",
  );
  const safeRange = safeBlock?.querySelector("input.slider");
  if (safeRange) setRange(safeRange, "12");
  await sleep(300);
  clickButton("恢复本页默认");
  await sleep(400);
  document.querySelector(".dialog .btn-primary")?.click();
  await sleep(500);
  check(
    "主题页恢复 material 与安全区",
    prefs().material === "flat" && prefs().safeTopExtra === 0,
    JSON.stringify({ material: prefs().material, safeTop: prefs().safeTopExtra }),
  );

  document.querySelector(".drawer-crumb")?.click();
  await sleep(300);
  await clickItem("关于");
  check(
    "关于页版本",
    (document.querySelector(".about-version")?.textContent || "").includes("1.0.2"),
    document.querySelector(".about-version")?.textContent ?? "",
  );
  const aboutLabels = [...document.querySelectorAll(".about-row-label")].map((e) => e.textContent);
  check(
    "关于页格式与侧栏同源",
    aboutLabels.includes("文本") &&
      aboutLabels.includes("电子书") &&
      aboutLabels.includes("漫画"),
    aboutLabels.join("/"),
  );
  document.querySelector('button[aria-label="关闭设置"]')?.click();

  return out;
})()`;

/* 窄屏（P0-01）：用 CDP 把视口改成 393×420，菜单必须可滚、可切排序与视图 */
const NARROW_SCRIPT = String.raw`(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const out = [];
  const check = (name, ok, detail) => out.push({ name, ok: !!ok, detail: detail ?? "" });
  const prefs = () => JSON.parse(localStorage.getItem("reader.prefs.v1") || "{}");
  await sleep(400);

  const filter = document.querySelector(".topbar-filter");
  const sortBtn = document.querySelector(".topbar-sort");
  const seg = document.querySelector(".segmented");
  check("窄屏保留分类入口", !!filter && getComputedStyle(filter).display !== "none");
  check("窄屏顶栏排序隐藏", !!sortBtn && getComputedStyle(sortBtn).display === "none");
  check("窄屏顶栏视图隐藏", !!seg && getComputedStyle(seg).display === "none");

  filter?.click();
  await sleep(350);
  const menu = document.querySelector(".book-menu");
  const groups = [...document.querySelectorAll(".menu-group-label")].map((e) => e.textContent.trim());
  check("窄屏菜单含排序与视图", groups.includes("排序") && groups.includes("视图"), groups.join("/"));
  check(
    "窄屏菜单含三种排序",
    document.querySelectorAll('[role="group"][aria-label="排序"] [role="menuitemradio"]').length === 3,
  );
  const r = menu?.getBoundingClientRect();
  check(
    "窄屏菜单不超出窗口",
    !!r && r.left >= 0 && r.top >= 0 && r.right <= innerWidth + 0.5 && r.bottom <= innerHeight + 0.5,
    r ? [r.left, r.top, r.right, r.bottom].map(Math.round).join(",") : "没有菜单",
  );

  const viewList = [...menu.querySelectorAll('[role="group"][aria-label="视图"] [role="menuitemradio"]')].find(
    (b) => (b.textContent || "").includes("列表视图"),
  );
  viewList?.click();
  await sleep(500);
  check("窄屏切列表视图", !!document.querySelector(".shelf-list") && prefs().view === "list", prefs().view);
  const head = document.querySelector(".list-head")?.textContent ?? "";
  check("列表头写「格式」", head.includes("格式") && !head.includes("类型"), head.replace(/\s+/g, " "));

  document.querySelector(".topbar-filter")?.click();
  await sleep(300);
  const m2 = document.querySelector(".book-menu");
  [...m2.querySelectorAll('[role="group"][aria-label="排序"] [role="menuitemradio"]')]
    .find((b) => (b.textContent || "").includes("标题"))
    ?.click();
  await sleep(500);
  check("窄屏切标题排序", prefs().sort === "title", prefs().sort);

  document.querySelector(".topbar-filter")?.click();
  await sleep(300);
  const m3 = document.querySelector(".book-menu");
  if (m3) m3.scrollTop = 40;
  await sleep(250);
  check("菜单内部滚动不关闭", !!document.querySelector(".book-menu"));
  document.body.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
  await sleep(300);
  check("点击外部关闭菜单", !document.querySelector(".book-menu"));

  const before = document.querySelectorAll(".shelf-row").length;
  document.querySelector(".topbar-filter")?.click();
  await sleep(300);
  const m4 = document.querySelector(".book-menu");
  [...m4.querySelectorAll('[role="group"][aria-label="分类"] [role="menuitemradio"]')]
    .find((b) => (b.textContent || "").includes("电子书"))
    ?.click();
  await sleep(500);
  const after = document.querySelectorAll(".shelf-row").length;
  check("窄屏分类筛选与列表配合", after > 0 && after < before, before + " → " + after);

  return out;
})()`;

/* 大书库分页：`?shelf=600` 由 devMock 造书，单独一段脚本核对首屏与加载更多 */
const PAGING_SCRIPT = String.raw`(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const waitFor = async (fn, ms = 8000) => {
    const t0 = Date.now();
    while (Date.now() - t0 < ms) {
      const v = fn();
      if (v) return v;
      await sleep(80);
    }
    return null;
  };
  const out = [];
  const check = (name, ok, detail) => out.push({ name, ok: !!ok, detail: detail ?? "" });

  await waitFor(() => document.querySelector(".shelf-grid .book-card"), 8000);
  const first = document.querySelectorAll(".shelf-grid .book-card").length;
  check("大库首屏分页", first === 300, first + " 张");
  const more = document.querySelector(".shelf-more button");
  check("加载更多入口", !!more, more ? more.textContent.trim() : "没有按钮");
  if (more) {
    more.click();
    await waitFor(() => document.querySelectorAll(".shelf-grid .book-card").length > 300, 4000);
    const second = document.querySelectorAll(".shelf-grid .book-card").length;
    check("加载更多生效", second === 600, second + " 张");
  }
  return out;
})()`;

// 先开 600 本的假书架核对分页，再回默认书架跑主脚本
const pagingUrl = new URL(URL_BASE);
pagingUrl.searchParams.set("shelf", "600");
await send("Page.navigate", { url: pagingUrl.toString() });
await sleep(2500);
try {
  console.log("分页页：", await evaluate("location.href + ' | ' + document.title + ' | ' + navigator.userAgent"));
} catch {
  /* 上下文可能已重建 */
}
let pagingRows = [];
try {
  pagingRows = await evaluate(PAGING_SCRIPT);
} catch (e) {
  pagingRows = [{ name: "大库分页", ok: false, detail: String(e).slice(0, 80) }];
}
await send("Page.navigate", { url: URL_BASE });
await sleep(2500);
try {
  console.log("主页面：", await evaluate("location.href + ' | ' + document.title + ' | ' + navigator.userAgent"));
} catch {
  /* 上下文可能已重建 */
}

/* 增量回传：页面脚本每完成一项就打印一行，中途崩了也留着前面的结果 */
const collected = [];
let printed = 0;
const flushIncremental = async () => {
  try {
    const n = await evaluate("window.__smokeOut ? window.__smokeOut.length : 0");
    if (typeof n !== "number" || n <= printed) return;
    const chunk = await evaluate(`JSON.stringify(window.__smokeOut.slice(${printed}, ${n}))`);
    for (const item of JSON.parse(chunk)) {
      collected.push(item);
      console.log(`· ${item.ok ? "✓" : "✗"} ${item.name}${item.detail ? "  " + item.detail : ""}`);
    }
    printed = n;
  } catch {
    /* 页面正在导航或上下文已销毁 */
  }
};
const poller = setInterval(() => void flushIncremental(), 1500);

let rows = null;
let crash = null;
try {
  rows = await evaluate(SCRIPT);
  await send("Emulation.setDeviceMetricsOverride", {
    width: 393,
    height: 420,
    deviceScaleFactor: 2,
    mobile: true,
  });
  await sleep(500);
  rows = rows.concat(await evaluate(NARROW_SCRIPT));
} catch (e) {
  crash = e;
} finally {
  clearInterval(poller);
  if (crash) {
    await flushIncremental();
    let snap = "";
    try {
      snap = await evaluate("window.__smokeSnapshot ? window.__smokeSnapshot() : 'no-snapshot'");
    } catch {
      /* 上下文已经没了 */
    }
    console.error(`\n冒烟中断：${String(crash).split("\n")[0].slice(0, 300)}`);
    if (snap) console.error(`页面状态：${snap}`);
    if (collected.length) {
      const failedSoFar = collected.filter((row) => !row.ok).length;
      console.error(`中断前已完成 ${collected.length} 项，失败 ${failedSoFar} 项（明细见上方增量输出）`);
    }
    if (pagingRows.length) {
      console.error("分页脚本结果：");
      for (const row of pagingRows) {
        console.error(`  ${row.ok ? "✓" : "✗"} ${row.name}${row.detail ? "  " + row.detail : ""}`);
      }
    }
    printPageIssues();
  }
  ws.close();
  edge.kill();
  try {
    rmSync(profile, { recursive: true, force: true });
  } catch {
    /* Windows 上偶发占用，忽略 */
  }
}
if (crash) process.exit(1);

rows = [...pagingRows, ...rows];
printPageIssues();

let failed = 0;
for (const row of rows) {
  if (!row.ok) failed += 1;
  const mark = row.ok ? "✓" : "✗";
  const detail = row.detail ? `  ${row.detail}` : "";
  console.log(`${mark} ${row.name}${detail}`);
}
console.log(failed === 0 ? `\n全部通过（${rows.length} 项）` : `\n失败 ${failed} / ${rows.length} 项`);
process.exit(failed === 0 ? 0 : 1);
