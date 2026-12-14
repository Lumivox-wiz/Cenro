import { useEffect, useRef, useState } from "react";
import type { PDFDocumentProxy } from "pdfjs-dist";
import { logError } from "../../lib/log";
import type { AnnotationKind } from "../../api";
import { registerPdfSelectionPaint, unregisterPdfSelectionPaint } from "../../lib/pdfSelectionPaint";

/** 画在页面上的一条标注：矩形已是归一化值（0–1），与缩放无关 */
export interface PageHighlight {
  id: string;
  kind: AnnotationKind;
  rects: [number, number, number, number][];
}

interface Props {
  doc: PDFDocumentProxy;
  /** 0 基页码 */
  index: number;
  scale: number;
  rotation: number;
  /** 滚动模式下进入视口才渲染 */
  lazy?: boolean;
  onVisible?: (index: number) => void;
  /** 这一页上的划线 / 批注 */
  highlights?: PageHighlight[];
}

/*
 * 文本层选区增强。
 *
 * 底层 TextLayer 只负责把每段文字摆到位置上；跨 span 拖选要连续，还需要官方
 * TextLayerBuilder 的两样东西：容器末尾的 endOfContent 占位层，以及拖选期间的
 * selecting 类。缺了它们，浏览器原生选区会在绝对定位的 span 之间断裂，表现为
 * 「一句话被切成多块蓝色」。逻辑照抄 pdfjs-dist 6.5.438 的 web/pdf_viewer.mjs。
 */
interface TextLayerSelectionEntry {
  end: HTMLElement;
  onMouseDown: () => void;
}

const textLayerSelections = new Map<HTMLElement, TextLayerSelectionEntry>();
let textLayerSelectionAC: AbortController | null = null;
let isFirefoxOrModernChromium: boolean | undefined;
let prevSelectionRange: Range | null = null;

/**
 * 现代引擎（Chromium ≥148 / Firefox）原生就能跨 span 连续取词，
 * 不需要 endOfContent 占位层。判定与下方挂载逻辑共用同一份表达式。
 */
function isModernSelectionEngine(end: HTMLElement): boolean {
  if (getComputedStyle(end).getPropertyValue("-moz-user-select") === "none") return true;
  const brands = (
    navigator as Navigator & { userAgentData?: { brands: { brand: string; version: string }[] } }
  ).userAgentData?.brands;
  const version =
    brands?.find((b) => b.brand === "Chromium")?.version ??
    /\bChrome\/(\d+)\b/.exec(navigator.userAgent)?.[1];
  return !!version && parseInt(version, 10) >= 148;
}

function resetTextLayerSelection(end: HTMLElement, textLayer: HTMLElement) {
  textLayer.append(end);
  end.style.width = "";
  end.style.height = "";
  textLayer.classList.remove("selecting");
}

function enableGlobalSelectionListener() {
  if (textLayerSelectionAC) return;
  textLayerSelectionAC = new AbortController();
  const { signal } = textLayerSelectionAC;
  let isPointerDown = false;

  document.addEventListener("pointerdown", () => {
    isPointerDown = true;
  }, { signal });
  document.addEventListener("pointerup", () => {
    isPointerDown = false;
    textLayerSelections.forEach(({ end }, layer) => resetTextLayerSelection(end, layer));
  }, { signal });
  window.addEventListener("blur", () => {
    isPointerDown = false;
    textLayerSelections.forEach(({ end }, layer) => resetTextLayerSelection(end, layer));
  }, { signal });
  document.addEventListener("keyup", () => {
    if (!isPointerDown) {
      textLayerSelections.forEach(({ end }, layer) => resetTextLayerSelection(end, layer));
    }
  }, { signal });

  document.addEventListener("selectionchange", () => {
    const selection = document.getSelection();
    if (!selection || selection.rangeCount === 0) {
      textLayerSelections.forEach(({ end }, layer) => resetTextLayerSelection(end, layer));
      return;
    }

    const activeLayers = new Set<HTMLElement>();
    for (let i = 0; i < selection.rangeCount; i++) {
      const range = selection.getRangeAt(i);
      if (range.collapsed && !isPointerDown) continue;
      for (const layer of textLayerSelections.keys()) {
        if (!activeLayers.has(layer) && range.intersectsNode(layer)) activeLayers.add(layer);
      }
    }
    for (const [layer, { end }] of textLayerSelections) {
      if (activeLayers.has(layer)) layer.classList.add("selecting");
      else resetTextLayerSelection(end, layer);
    }

    if (isFirefoxOrModernChromium === undefined) {
      const first = textLayerSelections.values().next().value as
        | TextLayerSelectionEntry
        | undefined;
      if (!first) return;
      isFirefoxOrModernChromium = isModernSelectionEngine(first.end);
    }
    // 新版 Chromium 原生就能跨 span 连续取词，不需要挪占位层
    if (isFirefoxOrModernChromium) return;

    // 老 Chromium / Firefox：把 endOfContent 挪到选区锚点旁边，拖出文字范围时才不会跳回开头
    const range = selection.getRangeAt(0);
    const modifyStart =
      !!prevSelectionRange &&
      (range.compareBoundaryPoints(Range.END_TO_END, prevSelectionRange) === 0 ||
        range.compareBoundaryPoints(Range.START_TO_END, prevSelectionRange) === 0);
    let anchor: Node = modifyStart ? range.startContainer : range.endContainer;
    if (anchor.nodeType === Node.TEXT_NODE) anchor = anchor.parentNode as Node;
    if ((anchor as Element).classList?.contains("highlight")) anchor = anchor.parentNode as Node;
    if (!modifyStart && range.endOffset === 0) {
      do {
        while (!anchor.previousSibling) anchor = anchor.parentNode as Node;
        anchor = anchor.previousSibling as Node;
      } while (!anchor.childNodes.length);
    }
    const parentLayer = (anchor as Element).parentElement?.closest<HTMLElement>(".pdf-text-layer");
    const entry = parentLayer ? textLayerSelections.get(parentLayer) : undefined;
    if (parentLayer && entry) {
      entry.end.style.width = parentLayer.style.width;
      entry.end.style.height = parentLayer.style.height;
      entry.end.style.userSelect = "text";
      anchor.parentElement?.insertBefore(entry.end, modifyStart ? anchor : anchor.nextSibling);
    }
    prevSelectionRange = range.cloneRange();
  }, { signal });
}

function registerTextLayerSelection(container: HTMLElement) {
  unregisterTextLayerSelection(container);
  const end = document.createElement("div");
  end.className = "endOfContent";
  container.append(end);
  /*
   * 现代 Chromium / Firefox 直接不启用这套增强。
   *
   * endOfContent 在拖选时会被升到整层（.selecting 时 top:0），它带着
   * user-select:none：指针一旦离开文字 span（行尾、行间空隙），Chromium
   * 会把选区终点冻结在离开前的位置——实机表现为「行尾最后一个字选不中」
   * 和「跨行拖选在行间隙截断」。现代引擎原生支持跨 span 连续取词，
   * 这段占位层只对旧 Chromium 有意义。
   */
  if (isModernSelectionEngine(end)) {
    end.remove();
    return;
  }
  const onMouseDown = () => container.classList.add("selecting");
  container.addEventListener("mousedown", onMouseDown);
  textLayerSelections.set(container, { end, onMouseDown });
  enableGlobalSelectionListener();
}

function unregisterTextLayerSelection(container: HTMLElement) {
  const entry = textLayerSelections.get(container);
  if (entry) {
    container.removeEventListener("mousedown", entry.onMouseDown);
    entry.end.remove();
    textLayerSelections.delete(container);
  }
  container.classList.remove("selecting");
  if (textLayerSelections.size === 0) {
    textLayerSelectionAC?.abort();
    textLayerSelectionAC = null;
    prevSelectionRange = null;
  }
}

/**
 * 单页渲染单元。分页模式直接渲染，滚动模式交给 IntersectionObserver，
 * 离屏页只占位不建 canvas —— 这是 720 页文档内存不爆的关键。
 */
export default function PdfPage({
  doc,
  index,
  scale,
  rotation,
  lazy = false,
  onVisible,
  highlights,
}: Props) {
  const wrapRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const textRef = useRef<HTMLDivElement>(null);
  const selRef = useRef<HTMLDivElement>(null);
  const [visible, setVisible] = useState(!lazy);
  const [size, setSize] = useState<{ w: number; h: number } | null>(null);

  useEffect(() => {
    if (!lazy) {
      setVisible(true);
      return;
    }
    const el = wrapRef.current;
    if (!el) return;
    const observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          if (!entry.isIntersecting) continue;
          setVisible(true);
          onVisible?.(index);
        }
      },
      { rootMargin: "800px 0px" },
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, [lazy, index, onVisible]);

  useEffect(() => {
    if (!visible) return;
    let cancelled = false;
    let task: { cancel: () => void } | null = null;
    const container = textRef.current;

    // 缩放 / 旋转时先清掉旧文本层：画布已经按新尺寸重绘，旧字号的字会短暂压在
    // 新画面上，看起来像文字重叠。清空后等新文本层就绪，中间只有一瞬没有文字。
    if (container) container.replaceChildren();

    (async () => {
      try {
        const page = await doc.getPage(index + 1);
        if (cancelled) return;

        const viewport = page.getViewport({ scale, rotation });
        setSize({ w: viewport.width, h: viewport.height });

        const canvas = canvasRef.current;
        if (!canvas) return;

        const dpr = window.devicePixelRatio || 1;
        const hiRes = page.getViewport({ scale: scale * dpr, rotation });
        canvas.width = Math.floor(hiRes.width);
        canvas.height = Math.floor(hiRes.height);
        canvas.style.width = `${viewport.width}px`;
        canvas.style.height = `${viewport.height}px`;

        const renderTask = page.render({ canvas, viewport: hiRes });
        task = renderTask;
        await renderTask.promise;
        if (cancelled) return;

        /*
         * 文本层：透明文字叠在 canvas 上，只为「能选」。
         *
         * 没有它，PDF 里选不了字，也就没法划线——pdf.js 自己不做选择，
         * 它只把每段文字的位置算好塞进 DOM，选中与取矩形交给浏览器。
         * 这层必须与 canvas 同尺寸同位置，否则选出来的框会偏。
         */
        if (container) {
          const textContent = await page.getTextContent();
          if (cancelled) return;
          container.replaceChildren();
          // 文本层的尺寸与字号都由这几个变量算出来（见 reader.css 的说明）
          container.style.setProperty("--total-scale-factor", String(viewport.scale));
          container.style.setProperty("--scale-round-x", "1px");
          container.style.setProperty("--scale-round-y", "1px");
          const { TextLayer } = await import("pdfjs-dist");
          const layer = new TextLayer({ textContentSource: textContent, container, viewport });
          await layer.render();
          // 渲染完成后再挂选区占位层；其间若已卸载/换页，就不注册
          if (!cancelled) registerTextLayerSelection(container);
        }
        page.cleanup();
      } catch (e) {
        if (!(e instanceof Error) || !/cancel/i.test(e.message)) {
          // 单页失败不打断整本，保留占位；同时写进运行日志，排查时不用再靠猜
          console.warn("PDF 页渲染失败", index, e);
          logError(`PDF 第 ${index + 1} 页渲染失败：${e instanceof Error ? e.message : String(e)}`);
        }
      }
    })();

    return () => {
      cancelled = true;
      task?.cancel();
      if (container) unregisterTextLayerSelection(container);
    };
  }, [visible, doc, index, scale, rotation]);

  // 视觉选区层：随页面挂载注册；选区变化由模块统一监听，这里只提供页面与图层
  useEffect(() => {
    const page = wrapRef.current;
    const layer = selRef.current;
    if (!page || !layer) return;
    registerPdfSelectionPaint(page, layer);
    return () => unregisterPdfSelectionPaint(page);
  }, []);

  return (
    <div
      className="pdf-page"
      ref={wrapRef}
      data-page={index}
      style={size ? { width: `${size.w}px`, height: `${size.h}px` } : undefined}
    >
      {visible ? (
        <>
          <canvas ref={canvasRef} className="pdf-canvas" />
          <div className="pdf-text-layer" ref={textRef} />
          {/* 原生 ::selection 在 PDF 文本层上会画断，用这一层自绘蓝色选区 */}
          <div className="pdf-sel-layer" ref={selRef} aria-hidden="true" />
          {highlights && highlights.length > 0 && (
            <div className="pdf-hl-layer" aria-hidden="true">
              {highlights.flatMap((item) =>
                item.rects.map((r, i) => (
                  <span
                    key={`${item.id}-${i}`}
                    className={`pdf-hl pdf-hl-${item.kind}`}
                    style={{
                      left: `${r[0] * 100}%`,
                      top: `${r[1] * 100}%`,
                      width: `${Math.max(0, r[2] - r[0]) * 100}%`,
                      height: `${Math.max(0, r[3] - r[1]) * 100}%`,
                    }}
                  />
                )),
              )}
            </div>
          )}
        </>
      ) : (
        <div className="pdf-page-placeholder" />
      )}
    </div>
  );
}
