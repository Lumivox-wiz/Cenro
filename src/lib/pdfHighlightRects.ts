/**
 * PDF 选区矩形合并。
 *
 * 原生 `getClientRects()` 是逐 span 上报的：pdf.js 文本层 span 的宽度与 canvas
 * 实际字宽不完全一致，两端对齐排版的字距空隙也会被如实保留，直接落库会得到
 * 断续的细带。这里按「行」聚合并把同一行相邻的片段接成整条，供高亮 / 笔记共用。
 *
 * 输入输出都是页面内的 CSS 像素矩形；归一化仍由调用方负责。
 */

export interface RawRect {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

export type MergedRect = RawRect;

/** 阈值集中在这里，调参只改这一处 */
export const PDF_RECT_MERGE = {
  /** 判定「完全重复」的四边容差（px）：只吸收浮点误差，不吞部分重叠 */
  duplicateEps: 0.5,
  /** 垂直重叠超过较小矩形高度的这个比例，视为同一行 */
  lineOverlapRatio: 0.5,
  /** 同一行内水平间隙超过「中位行高 × 该倍数」时分段（防双栏 / 表格跨列误并） */
  columnGapFactor: 2,
  /** 宽或高小于该值的矩形丢弃（与旧逻辑一致） */
  minSide: 1,
};

const rectHeight = (r: RawRect) => r.bottom - r.top;
const rectWidth = (r: RawRect) => r.right - r.left;
const centerY = (r: RawRect) => (r.top + r.bottom) / 2;

function median(values: number[]): number {
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

/** 只有四边都在容差内的「完全重复」才去掉；部分重叠代表不同文字范围，必须保留 */
export function dedupeRects(rects: RawRect[], eps = PDF_RECT_MERGE.duplicateEps): RawRect[] {
  const kept: RawRect[] = [];
  for (const r of rects) {
    const duplicated = kept.some(
      (o) =>
        Math.abs(o.left - r.left) <= eps &&
        Math.abs(o.top - r.top) <= eps &&
        Math.abs(o.right - r.right) <= eps &&
        Math.abs(o.bottom - r.bottom) <= eps,
    );
    if (!duplicated) kept.push(r);
  }
  return kept;
}

/** 行心取垂直中心的中位数、行高取高度的中位数，避免个别异常 span 把带子拉歪 */
export function lineStats(group: RawRect[]): { center: number; height: number } {
  return { center: median(group.map(centerY)), height: median(group.map(rectHeight)) };
}

/**
 * 合并一组页面内的原始矩形：
 * 1) 去完全重复；
 * 2) 按「垂直重叠 > 较小高度一半」聚类成行（并查集，不依赖简单排序）；
 * 3) 行内按水平间隙分段，每段一条；
 * 4) 每行用中位行心 / 中位行高统一上下边界。
 */
export function mergeSelectionRects(input: RawRect[]): MergedRect[] {
  const { duplicateEps, lineOverlapRatio, columnGapFactor, minSide } = PDF_RECT_MERGE;
  const usable = input.filter(
    (r) => rectWidth(r) >= minSide && rectHeight(r) >= minSide && Number.isFinite(r.left + r.top + r.right + r.bottom),
  );
  const rects = dedupeRects(usable, duplicateEps);
  if (rects.length === 0) return [];

  const parent = rects.map((_, i) => i);
  const find = (i: number): number => (parent[i] === i ? i : (parent[i] = find(parent[i])));
  const union = (a: number, b: number) => {
    const ra = find(a);
    const rb = find(b);
    if (ra !== rb) parent[rb] = ra;
  };
  for (let i = 0; i < rects.length; i += 1) {
    for (let j = i + 1; j < rects.length; j += 1) {
      const overlap =
        Math.min(rects[i].bottom, rects[j].bottom) - Math.max(rects[i].top, rects[j].top);
      if (overlap > lineOverlapRatio * Math.min(rectHeight(rects[i]), rectHeight(rects[j]))) {
        union(i, j);
      }
    }
  }

  const groups = new Map<number, RawRect[]>();
  rects.forEach((r, i) => {
    const root = find(i);
    const list = groups.get(root);
    if (list) list.push(r);
    else groups.set(root, [r]);
  });

  const merged: MergedRect[] = [];
  for (const group of groups.values()) {
    const { center, height: lineHeight } = lineStats(group);
    const top = center - lineHeight / 2;
    const bottom = center + lineHeight / 2;
    const sorted = [...group].sort((a, b) => a.left - b.left || a.right - b.right);
    let segLeft = sorted[0].left;
    let segRight = sorted[0].right;
    const flush = () => {
      if (segRight - segLeft >= minSide) merged.push({ left: segLeft, top, right: segRight, bottom });
    };
    for (let i = 1; i < sorted.length; i += 1) {
      const r = sorted[i];
      // 双栏 / 表格两列之间是宽水平间隙；正文两端对齐的字距远小于 2 倍行高
      if (r.left - segRight > columnGapFactor * lineHeight) {
        flush();
        segLeft = r.left;
        segRight = r.right;
      } else {
        segRight = Math.max(segRight, r.right);
      }
    }
    flush();
  }

  // 按阅读顺序输出：先上后下，再左后右；调用方用第一条定位浮层
  merged.sort((a, b) => a.top - b.top || a.left - b.left);
  return merged;
}
