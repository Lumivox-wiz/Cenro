/**
 * PDF 自绘视觉选区。
 *
 * Chromium 在绘制原生 `::selection` 时，对 PDF.js 文本层这种
 * `transform: scaleX(...)` 的绝对定位 span 会出现背景断层：Range 与复制结果
 * 都是完整的，但蓝色看起来断开。这里把原生选区颜色设为透明，改用每页一层
 * 自绘矩形来画——坐标换算到页面百分比，随页面滚动/缩放天然对齐。
 *
 * 数据源始终是浏览器原生 Selection；本模块只读 `Range.getClientRects()`，
 * 不修改选区，也不参与复制 / 搜索 / 高亮 / 笔记。
 */
import { mergeSelectionRects, type RawRect } from "./pdfHighlightRects";

/** 页面元素 → 该页的视觉选区层 */
const layers = new Map<HTMLElement, HTMLElement>();
let listener: AbortController | null = null;
let frame = 0;

function paint() {
  frame = 0;
  for (const layer of layers.values()) {
    if (layer.childElementCount) layer.replaceChildren();
  }

  const selection = document.getSelection();
  if (!selection || selection.rangeCount === 0 || selection.isCollapsed) return;

  for (let i = 0; i < selection.rangeCount; i += 1) {
    const range = selection.getRangeAt(i);
    const clientRects: RawRect[] = [];
    for (const r of Array.from(range.getClientRects())) {
      if (r.width < 1 || r.height < 1) continue;
      clientRects.push({ left: r.left, top: r.top, right: r.right, bottom: r.bottom });
    }
    if (clientRects.length === 0) continue;

    for (const [page, layer] of layers) {
      const box = page.getBoundingClientRect();
      if (box.width <= 0 || box.height <= 0) continue;
      const local: RawRect[] = [];
      for (const r of clientRects) {
        // 只画落在这一页里的部分；跨页选择由各页各自裁切
        const left = Math.max(r.left, box.left);
        const right = Math.min(r.right, box.right);
        const top = Math.max(r.top, box.top);
        const bottom = Math.min(r.bottom, box.bottom);
        if (right - left < 0.5 || bottom - top < 0.5) continue;
        local.push({
          left: left - box.left,
          top: top - box.top,
          right: right - box.left,
          bottom: bottom - box.top,
        });
      }
      if (local.length === 0) continue;

      // 复用高亮的按行合并：只做行内 min/max、不跨行、不扩到未选中的文字
      for (const m of mergeSelectionRects(local)) {
        const piece = document.createElement("div");
        piece.className = "pdf-sel-piece";
        piece.style.left = `${(m.left / box.width) * 100}%`;
        piece.style.top = `${(m.top / box.height) * 100}%`;
        piece.style.width = `${((m.right - m.left) / box.width) * 100}%`;
        piece.style.height = `${((m.bottom - m.top) / box.height) * 100}%`;
        layer.append(piece);
      }
    }
  }
}

function schedule() {
  if (frame) return;
  frame = requestAnimationFrame(paint);
}

function enable() {
  if (listener) return;
  listener = new AbortController();
  const { signal } = listener;
  document.addEventListener("selectionchange", schedule, { signal });
  window.addEventListener("resize", schedule, { signal });
}

export function registerPdfSelectionPaint(page: HTMLElement, layer: HTMLElement) {
  layers.set(page, layer);
  enable();
  schedule();
}

export function unregisterPdfSelectionPaint(page: HTMLElement) {
  const layer = layers.get(page);
  if (layer) {
    layer.replaceChildren();
    layers.delete(page);
  }
  if (layers.size === 0) {
    listener?.abort();
    listener = null;
    if (frame) {
      cancelAnimationFrame(frame);
      frame = 0;
    }
  }
}
