import { useEffect, useRef, useState } from "react";
import { Highlighter, NotebookPen, X } from "lucide-react";
import { readSelection, watchRectChange, type SelectionTarget } from "../../lib/highlight";
import { IS_MOBILE } from "../../lib/platform";

interface Props {
  /** 正文容器。每次读都现取——换章会换掉整个节点 */
  getRoot: () => HTMLElement | null;
  /** 正文还没到位 / 面板打开时不接管选区 */
  enabled: boolean;
  /** 落库中：按钮先置灰，避免连点出两条一样的标注 */
  busy?: boolean;
  /**
   * 自定义选区解释器。默认按「章内字符偏移」算锚点（文本类格式）；
   * PDF 没有这层偏移，改存页码 + 归一化矩形，由调用方给一份实现。
   */
  resolve?: (root: HTMLElement) => SelectionTarget | null;
  /**
   * 阅读上下文标识（书 + 页码 + 缩放 + 旋转）。变化时旧选区快照必然失效：
   * 翻页/缩放会重挂载文本层，节点被移除后 Chromium 不会补发 selectionchange，
   * 必须主动清掉快照，否则浮条残留、还可能用旧目标落标注。
   */
  resetKey?: string;
  onCreate: (kind: "highlight" | "note", target: SelectionTarget, note: string | null) => void;
}

/**
 * 划词后浮在选区旁的操作条。
 *
 * 只做两件事：记下「选区快照」和画浮条。快照在选中那一刻就算好并冻结，
 * 之后无论浏览器把选区交还给谁（点按钮、聚焦输入框都会清选区），
 * 用的都是这份快照——这是划词功能最容易被搞坏的地方。
 *
 * 不接管「选中」这个动作本身：浏览器原生的长按选词、拖选、双击选词
 * 都比自己实现的好用，尤其在有系统选择手柄的移动端。
 */
export default function SelectionActions({ getRoot, enabled, busy, resolve, resetKey, onCreate }: Props) {
  const [target, setTarget] = useState<SelectionTarget | null>(null);
  const [noteMode, setNoteMode] = useState(false);
  const [draft, setDraft] = useState("");
  // 调用方通常内联传 getRoot（每次渲染都是新函数），存进 ref 才不会反复重挂监听
  const rootOf = useRef(getRoot);
  rootOf.current = getRoot;
  const resolveOf = useRef(resolve);
  resolveOf.current = resolve;
  // 快照对应的阅读上下文；提交时若与当前 resetKey 不一致，说明快照已过期
  const targetKey = useRef<string | undefined>(undefined);
  const resetKeyOf = useRef(resetKey);
  resetKeyOf.current = resetKey;
  const cardRef = useRef<HTMLDivElement>(null);
  const areaRef = useRef<HTMLTextAreaElement>(null);
  const timer = useRef<number | undefined>(undefined);
  /** 拖选进行中：此时不弹浮条，否则指针下面会冒出一块可点区域，把拖选打断 */
  const pointerDown = useRef(false);

  // 选区变化：防抖 140ms；拖选期间只在松手后才解析并显示
  useEffect(() => {
    if (!enabled) {
      setTarget(null);
      setNoteMode(false);
      return;
    }

    const evaluate = () => {
      const root = rootOf.current();
      if (!root) return;
      const next = (resolveOf.current ?? readSelection)(root);
      // 选到正文外（工具栏、输入框）就当没选
      if (next) targetKey.current = resetKeyOf.current;
      setTarget(next);
    };

    const onSelectionChange = () => {
      // 写笔记时选区必然已经收起，这时候不能再跟着清掉快照
      if (noteMode) return;
      // 拖选过程中浏览器会连续触发 selectionchange；浮条必须等松手再出现
      if (pointerDown.current) return;
      window.clearTimeout(timer.current);
      timer.current = window.setTimeout(evaluate, 140);
    };

    const onPointerDown = (e: PointerEvent) => {
      // 点在浮条自身上不算（点按钮不该被当成新一轮拖选）
      if (cardRef.current?.contains(e.target as Node)) return;
      pointerDown.current = true;
    };

    const onPointerUp = () => {
      if (!pointerDown.current) return;
      pointerDown.current = false;
      window.clearTimeout(timer.current);
      // 松手后再等一下，让浏览器把最终选区定下来
      timer.current = window.setTimeout(evaluate, 60);
    };

    document.addEventListener("selectionchange", onSelectionChange);
    document.addEventListener("pointerdown", onPointerDown, true);
    document.addEventListener("pointerup", onPointerUp, true);
    document.addEventListener("pointercancel", onPointerUp, true);
    return () => {
      window.clearTimeout(timer.current);
      document.removeEventListener("selectionchange", onSelectionChange);
      document.removeEventListener("pointerdown", onPointerDown, true);
      document.removeEventListener("pointerup", onPointerUp, true);
      document.removeEventListener("pointercancel", onPointerUp, true);
    };
  }, [enabled, noteMode]);

  // 浮条位置是按视口坐标算的，滚动或窗口变化后就不对了，直接收起
  useEffect(() => {
    if (!target || noteMode) return;
    return watchRectChange(() => setTarget(null));
  }, [target, noteMode]);

  /*
   * 翻页 / 缩放 / 旋转 / 换书后，文本层节点会被整体移除：
   * Chromium 此时不补发 selectionchange，浮条若不主动清掉会一直挂在旧位置，
   * 且旧快照还能被提交成标注。resetKey 变化即视为上下文失效。
   */
  useEffect(() => {
    setTarget(null);
    setNoteMode(false);
    setDraft("");
  }, [resetKey]);

  // 点浮条以外的地方收起。用 pointerdown 而不是 click：
  // 点空白处立刻反应，不用等一次完整的按下-抬起
  useEffect(() => {
    if (!target) return;
    const onDown = (e: PointerEvent) => {
      if (cardRef.current?.contains(e.target as Node)) return;
      setTarget(null);
      setNoteMode(false);
    };
    document.addEventListener("pointerdown", onDown, true);
    return () => document.removeEventListener("pointerdown", onDown, true);
  }, [target]);

  useEffect(() => {
    if (noteMode) areaRef.current?.focus();
  }, [noteMode]);

  const close = () => {
    setTarget(null);
    setNoteMode(false);
    setDraft("");
    window.getSelection()?.removeAllRanges();
  };

  const submit = (kind: "highlight" | "note", note: string | null) => {
    if (!target) return;
    // 上下文已经变了（翻页/缩放/旋转/换书）：旧快照一律作废
    if (targetKey.current !== resetKeyOf.current) {
      setTarget(null);
      setNoteMode(false);
      return;
    }
    const root = rootOf.current();
    const fresh = root ? (resolveOf.current ?? readSelection)(root) : null;
    const selection = window.getSelection();
    const hasNativeSelection = !!selection && selection.rangeCount > 0 && !selection.isCollapsed;
    // 原生选区还在却解析不出来：目标已失效，中止提交
    if (hasNativeSelection && !fresh) {
      setTarget(null);
      setNoteMode(false);
      return;
    }
    // 打开笔记输入框会收起原生选区，此时沿用同一上下文里冻结的快照
    onCreate(kind, fresh ?? target, note);
    setTarget(null);
    setNoteMode(false);
    setDraft("");
    window.getSelection()?.removeAllRanges();
  };

  if (!target || !enabled) return null;

  const { rect } = target;
  const viewportH = window.innerHeight;
  /*
   * 放上方还是下方：
   * - 触屏优先放下方——安卓长按选词时系统自带一条「复制 / 全选」浮在选区上方，
   *   我们再挤上去就叠在一起了；
   * - 桌面优先放上方（鼠标离手最近、不挡下面的正文）；
   * - 无论哪种，越界了就翻到另一侧。
   */
  const placeBelow = IS_MOBILE ? rect.bottom < viewportH - 96 : rect.top <= 72;
  const mid = (rect.left + rect.right) / 2;
  const style: React.CSSProperties = {
    // 两侧留 110px：浮条本身约 200px 宽，clamp 保证不出屏
    left: noteMode ? "50%" : `clamp(110px, ${mid}px, calc(100vw - 110px))`,
    top: placeBelow ? rect.bottom + 10 : rect.top - 10,
    transform: placeBelow ? "translateX(-50%)" : "translate(-50%, -100%)",
    maxHeight: viewportH - 24,
  };

  return (
    <div
      ref={cardRef}
      className={noteMode ? "sel-bar sel-bar-note" : "sel-bar"}
      style={style}
      role="toolbar"
      aria-label="划词操作"
    >
      {noteMode ? (
        <>
          <textarea
            ref={areaRef}
            className="sel-note-input"
            value={draft}
            rows={3}
            maxLength={2000}
            placeholder="写下想法…"
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Escape") {
                e.preventDefault();
                setNoteMode(false);
              } else if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                e.preventDefault();
                submit("note", draft.trim() || null);
              }
            }}
          />
          <div className="sel-bar-row">
            <span className="sel-hint">⌘/Ctrl + Enter 保存</span>
            <button className="sel-btn" onClick={() => setNoteMode(false)} disabled={busy}>
              取消
            </button>
            <button
              className="sel-btn sel-btn-primary"
              onClick={() => submit("note", draft.trim() || null)}
              disabled={busy}
            >
              保存
            </button>
          </div>
        </>
      ) : (
        <>
          <button
            className="sel-btn"
            onClick={() => submit("highlight", null)}
            disabled={busy}
            title="高亮选中的文字"
          >
            <Highlighter size={15} strokeWidth={2} />
            高亮
          </button>
          <button
            className="sel-btn"
            onClick={() => setNoteMode(true)}
            disabled={busy}
            title="高亮并写一条笔记"
          >
            <NotebookPen size={15} strokeWidth={2} />
            笔记
          </button>
          <button className="sel-close" onClick={close} aria-label="取消">
            <X size={14} strokeWidth={2} />
          </button>
        </>
      )}
    </div>
  );
}
