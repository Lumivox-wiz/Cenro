/**
 * 主题切换的「调光」过渡。
 *
 * 为什么需要它：`data-theme` 是瞬切的，书架从 #f3f4f6 跳到 #17191e 只隔一帧。
 * 夜间点亮的那一下像被闪光灯扫过；护眼 / 纯黑之间切换同样硬。
 *
 * 为什么不给元素加 `color / background-color` 过渡：
 * 一层纸色到另一层纸色的差距太大，中途会经过一段谁也不像的脏灰，
 * 而且首帧要给全站元素重新计算过渡属性，代价与收益不成比例。
 *
 * 做法是把**旧纸色**铺满一屏再淡出：视觉上不是「颜色在变」，
 * 而是「光线缓过来」。只动一层 opacity，一个合成层，220ms。
 */

/** 淡出时长；比 CSS 里的过渡略长，留出最后一帧的余量 */
const WASH_MS = 220;
const CLEANUP_MS = WASH_MS + 80;

export function washFrom(color: string | null | undefined) {
  if (!color) return;
  // 同一时刻只留一层：快速连点主题时叠三层会变成一块更脏的色块
  document.querySelectorAll(".theme-wash").forEach((el) => el.remove());

  const el = document.createElement("div");
  el.className = "theme-wash";
  el.style.background = color;
  document.body.appendChild(el);

  /*
   * 必须等一帧再开始淡出：同一帧里「插入 + 改成 opacity 0」会被浏览器合并成
   * 一次样式计算，过渡根本不会启动，覆盖层会直接消失（等于没有）。
   */
  requestAnimationFrame(() => {
    requestAnimationFrame(() => {
      el.dataset.out = "true";
      window.setTimeout(() => el.remove(), CLEANUP_MS);
    });
  });
}

/**
 * 取「当前屏幕上占面积最大的那块底色」。
 *
 * 阅读页是浮在书架上的全屏层，此时该用正文纸色，而不是书架底色——
 * 否则在阅读页改阅读主题时，遮上来的是书架那层灰，反而更跳。
 */
export function screenPaperColor(): string | null {
  const reader = document.querySelector<HTMLElement>(".reader-shell");
  const target = reader ?? document.querySelector<HTMLElement>(".app-shell");
  if (!target) return null;
  const bg = getComputedStyle(target).backgroundColor;
  // transparent 说明底色在祖辈身上，退一层；仍拿不到就放弃过渡，宁可不做
  if (!bg || bg === "rgba(0, 0, 0, 0)" || bg === "transparent") return null;
  return bg;
}
