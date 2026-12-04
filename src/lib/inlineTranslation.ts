import type { JobBatchText } from "../api";
import type { TranslationView } from "./prefs";
import { isInTranslation, sourceTextSpans } from "./highlight";

/**
 * 正文内嵌译文。
 *
 * 坐标体系是这里最难的一点：划线锚点是「渲染后文本里的 UTF-16 下标」，
 * 只要往正文里塞译文文本，插入点之后的下标就全错了。
 *
 * 做法：译文节点一律带 `data-inline-translation`，`highlight.ts` 收集文本时跳过它们；
 * 「替换」模式则用 `data-inline-source` 把原文节点包成 `display:none`——
 * DOM 文本还在、下标不变，只是看不见。这样开/关译文都不影响已有划线。
 *
 * 块的身份沿用创建翻译任务时的同一套规则：
 * EPUB 是 `href:<href>` + 过滤后的块序号，TXT 是 `txt:<章号>` + 非空段序号。
 * 不对原文做模糊重定位：对不上就不插，绝不插到错误的段落里。
 */

/** 一条译文连同它当时的原文——原文没对上就宁可不插 */
export interface TranslationBlock {
  source: string;
  translated: string;
}

/** 章身份 → (块序号 → 原文/译文) */
export type TranslationIndex = Map<string, Map<number, TranslationBlock>>;

function normalizeSpace(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

/** 与 EpubViewer.translateChapter 共用，改一处必须同步另一处 */
export const EPUB_BLOCK_SELECTOR =
  "p, li, blockquote, dd, dt, figcaption, pre, h1, h2, h3, h4, h5, h6";

/** 把一条任务的批次汇成章内索引。译文为空的批次不进索引。 */
export function indexTranslations(batches: JobBatchText[]): TranslationIndex {
  const index: TranslationIndex = new Map();
  for (const batch of batches) {
    if (!batch.chapter_ref || batch.block_index == null) continue;
    let blocks = index.get(batch.chapter_ref);
    if (!blocks) {
      blocks = new Map();
      index.set(batch.chapter_ref, blocks);
    }
    batch.translated.forEach((text, i) => {
      if (text.trim()) {
        blocks!.set(batch.block_index! + i, {
          source: batch.source[i] ?? "",
          translated: text,
        });
      }
    });
  }
  return index;
}

/** 清掉上次注入的译文与原文包裹，恢复可重新注入的干净 DOM。 */
export function stripInline(root: Element) {
  root.querySelectorAll("[data-inline-translation]").forEach((el) => el.remove());
  root.querySelectorAll("[data-inline-source]").forEach((el) => {
    const parent = el.parentNode;
    if (!parent) return;
    while (el.firstChild) parent.insertBefore(el.firstChild, el);
    el.remove();
  });
  root.normalize();
}

function translationNode(text: string): HTMLSpanElement {
  const span = document.createElement("span");
  span.className = "inline-translation";
  span.dataset.inlineTranslation = "1";
  span.textContent = text;
  return span;
}

function hideSource(node: Text) {
  const wrap = document.createElement("span");
  wrap.dataset.inlineSource = "1";
  node.parentNode?.insertBefore(wrap, node);
  wrap.appendChild(node);
}

/** EPUB：过滤规则与提交翻译任务时逐字一致，序号才对得上。 */
function epubBlocks(root: Element): HTMLElement[] {
  const out: HTMLElement[] = [];
  root.querySelectorAll<HTMLElement>(EPUB_BLOCK_SELECTOR).forEach((el) => {
    if (el.parentElement?.closest("li, blockquote")) return;
    const text = (el.textContent ?? "").replace(/\s+/g, " ").trim();
    if (text) out.push(el);
  });
  return out;
}

function injectEpub(
  root: Element,
  blocks: Map<number, TranslationBlock>,
  view: Exclude<TranslationView, "off">,
) {
  epubBlocks(root).forEach((block, i) => {
    const item = blocks.get(i);
    if (!item) return;
    // 原文变了就不插。模糊重定位会把译文贴到别的段落上，宁可这一段没有译文。
    const current = (block.textContent ?? "").replace(/\s+/g, " ").trim();
    if (normalizeSpace(item.source) !== current) return;
    if (view === "replace") {
      const walker = document.createTreeWalker(block, NodeFilter.SHOW_TEXT);
      const nodes: Text[] = [];
      for (let n = walker.nextNode(); n; n = walker.nextNode()) {
        if (!isInTranslation(n)) nodes.push(n as Text);
      }
      nodes.forEach(hideSource);
    }
    block.appendChild(translationNode(item.translated));
  });
}

/** TXT 的空行切段，和 `jobs.ts` 里 `content.split(/\n+/)` 再过滤空白一致。 */
export function txtParagraphRanges(full: string): Array<{ start: number; end: number }> {
  const out: Array<{ start: number; end: number }> = [];
  const re = /\n+/g;
  let match: RegExpExecArray | null;
  let from = 0;
  while ((match = re.exec(full))) {
    if (full.slice(from, match.index).trim()) out.push({ start: from, end: match.index });
    from = re.lastIndex;
  }
  if (full.slice(from).trim()) out.push({ start: from, end: full.length });
  return out;
}

/** 在指定字符边界切开源文本节点，供插入译文 / 包裹原文用。 */
function splitSourceAt(root: Element, positions: number[]) {
  for (const pos of [...new Set(positions)].filter((p) => p > 0).sort((a, b) => b - a)) {
    for (const span of sourceTextSpans(root)) {
      const end = span.start + span.node.data.length;
      if (pos > span.start && pos < end) {
        span.node.splitText(pos - span.start);
        break;
      }
    }
  }
}

function injectTxt(
  root: Element,
  blocks: Map<number, TranslationBlock>,
  view: Exclude<TranslationView, "off">,
) {
  const initial = sourceTextSpans(root);
  const full = initial.map((s) => s.node.data).join("");
  const ranges = txtParagraphRanges(full);
  if (ranges.length === 0) return;

  splitSourceAt(root, ranges.flatMap((r) => [r.start, r.end]));
  const spans = sourceTextSpans(root);

  ranges.forEach((range, i) => {
    const item = blocks.get(i);
    if (!item) return;
    if (normalizeSpace(item.source) !== normalizeSpace(full.slice(range.start, range.end))) {
      return;
    }
    const seg = spans.filter(
      (s) => s.start >= range.start && s.start + s.node.data.length <= range.end,
    );
    const last = seg[seg.length - 1]?.node;
    if (!last) return;
    if (view === "replace") seg.forEach((s) => hideSource(s.node));
    last.parentNode?.insertBefore(translationNode(item.translated), last.nextSibling);
  });
}

/**
 * 幂等：先剥掉上次的注入，再按当前模式重来。
 *
 * 调用方必须在写入正文之后、paintMarks 之前跑它——译文节点会被划线收集器跳过，
 * 所以顺序反了也不会污染坐标，但先画后插会让新节点没有样式上下文。
 */
export function applyInlineTranslation(
  root: Element,
  chapterRef: string | null,
  index: TranslationIndex | null,
  view: TranslationView,
  kind: "epub" | "txt",
) {
  stripInline(root);
  if (view === "off" || !chapterRef || !index) return;
  const blocks = index.get(chapterRef);
  if (!blocks || blocks.size === 0) return;
  if (kind === "epub") injectEpub(root, blocks, view);
  else injectTxt(root, blocks, view);
}
