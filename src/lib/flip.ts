/**
 * 书架的两处位移动画：视图切换（网格 ⇄ 列表）与结果集变化（筛选 / 搜索 / 排序）。
 *
 * 为什么是 FLIP 而不是给容器加 transition：
 * 网格与列表是两个不同的 DOM 结构，React 换结构时元素是重建的，
 * 没有一条 CSS 属性可以「从卡片位置过渡到行位置」。FLIP 的做法是
 * 换之前记下每本书封面的位置，换之后立刻反向位移回去，再放开——
 * 元素本身瞬移，视觉上却连着。
 *
 * 三条克制：
 *
 * 1. **只让封面动，文字直接换**。封面的宽高比在两个视图里都是 2:3，
 *    scale 不失真；文字跟着缩会糊，跟着平移又对不齐，不如不参与。
 * 2. **滚动过就不播**。滚动会改变所有 rect，拿滚动前的坐标去位移等于全体乱飞。
 * 3. **位移小于 3px 不播**。书架每刷新一次 books 就重渲染一次，
 *    内容没变时 rect 也不会变，别为 0px 开动画。
 */

const EASING = "cubic-bezier(0.05, 0.7, 0.1, 1)"; // = --ease-flip

/** 一帧的位置快照。宽高一起存，才能算出 scale（网格 ⇄ 列表差 4.6 倍） */
export interface FlipBox {
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface FlipSnapshot {
  scroll: number;
  items: Map<string, FlipBox>;
}

export interface FlipOptions {
  /** 存活元素的位移时长 */
  move?: number;
  /** 新增元素的淡入时长 */
  enter?: number;
  /** 位移阈值（px）：小于它视为没动 */
  threshold?: number;
}

export interface FlipResult {
  animations: Animation[];
  /**
   * 这一帧的布局位置。
   *
   * **必须由 animate 之前的测量结果生成**，不能交给调用方在动画开始后再量：
   * getBoundingClientRect 会把 transform 算进去，量到的是「已经缩放 4.6 倍」
   * 的中间态，下一次切换就会以为已经到位、什么也不动。
   */
  snapshot: FlipSnapshot;
}

/**
 * 减少动效时整体跳过。
 *
 * global.css 那条 kill switch 只管 CSS transition / animation，
 * WAAPI 不在它的射程里——所以这里必须自己判一次，否则「尊重减少动效」
 * 在 JS 动效上是失效的。
 */
export function prefersReducedMotion(): boolean {
  return window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false;
}

/** 只管记录，不播动画。用于布局被外部因素改动后（侧栏收放、窗口缩放）刷新基线 */
export function captureFlip(root: HTMLElement, scroll: number): FlipSnapshot {
  const items = new Map<string, FlipBox>();
  for (const el of root.querySelectorAll<HTMLElement>("[data-flip-key]")) {
    const key = el.dataset.flipKey;
    if (!key) continue;
    const r = el.getBoundingClientRect();
    // 被 display:none 或尚未布局的元素不算「在原位」，记进去会让下次从 0,0 飞出来
    if (r.width < 2 || r.height < 2) continue;
    items.set(key, { x: r.left, y: r.top, w: r.width, h: r.height });
  }
  return { scroll, items };
}

/**
 * 从上一帧的位置过渡到当前布局，同时返回这一帧的基线快照。
 *
 * 返回的 Animation 由调用方持有：下一次变化前要先 cancel，
 * 否则量到的是动画中的位置。
 */
export function playFlip(
  root: HTMLElement,
  prev: FlipSnapshot | null,
  scroll: number,
  opts: FlipOptions = {},
): FlipResult {
  const move = opts.move ?? 220;
  const enter = opts.enter ?? 140;
  const threshold = opts.threshold ?? 3;
  const boxes = new Map<string, FlipBox>();
  const animations: Animation[] = [];

  /*
   * 三条前置条件不成立就只记录、不播：
   * 没有上一帧（首次挂载）、减少动效、滚动过（坐标全变了）。
   */
  const canPlay =
    !!prev &&
    prev.items.size > 0 &&
    !prefersReducedMotion() &&
    prev.scroll === scroll;

  for (const el of root.querySelectorAll<HTMLElement>("[data-flip-key]")) {
    const key = el.dataset.flipKey;
    if (!key) continue;
    const r = el.getBoundingClientRect();
    if (r.width < 2 || r.height < 2) continue;

    // 先量、先记，再决定动不动——顺序反了快照里就是动画中间的位置
    const box: FlipBox = { x: r.left, y: r.top, w: r.width, h: r.height };
    boxes.set(key, box);
    if (!canPlay) continue;

    const before = prev.items.get(key);

    if (!before) {
      /*
       * 新增的卡片：只淡入 + 上移 6px，不做放大或旋转。
       * 它要回答的是「这本书是新出现的」，不是「看它多漂亮」。
       */
      animations.push(
        el.animate(
          [
            { opacity: 0, transform: "translateY(6px)" },
            { opacity: 1, transform: "none" },
          ],
          { duration: enter, easing: EASING, fill: "none" },
        ),
      );
      continue;
    }

    const dx = before.x - box.x;
    const dy = before.y - box.y;
    const sx = before.w / box.w;
    const sy = before.h / box.h;

    if (
      Math.abs(dx) < threshold &&
      Math.abs(dy) < threshold &&
      Math.abs(sx - 1) < 0.02 &&
      Math.abs(sy - 1) < 0.02
    ) {
      continue;
    }

    animations.push(
      el.animate(
        [
          {
            // 左上角做原点：这样 translate 到旧位置后，size 也就是旧的 size
            transformOrigin: "top left",
            transform: `translate(${dx}px, ${dy}px) scale(${sx}, ${sy})`,
          },
          { transformOrigin: "top left", transform: "none" },
        ],
        { duration: move, easing: EASING, fill: "none" },
      ),
    );
  }

  return { animations, snapshot: { scroll, items: boxes } };
}
