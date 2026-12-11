import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { jobApi, type ChapterTranslation } from "../api";
import { JOB_EVENT, type JobEvent } from "./jobs";
import { indexTranslations, type TranslationIndex } from "./inlineTranslation";
import type { TranslateMode } from "./prefs";

/**
 * 当前章节的译文索引，供正文内嵌用。
 *
 * 按章取，而不是整本书只认一个任务：每章是独立任务，翻第 2 章时
 * 不能让第 1 章的内嵌译文整体消失。后端按「该章最新、至少译完一批、
 * 配置匹配」选任务，前端只负责增量合并。
 *
 * 每译完一批就**增量**取新批次（`sinceSeq`）并合并：整本几百批时
 * 全量重传会把 IPC 变成翻译本身的瓶颈。切换到另一个任务时必须重取全量，
 * 否则 `sinceSeq` 会按旧任务的序号把新任务的前几批裁掉。
 *
 * 加载失败一律当「没有译文」：译文是加速阅读的附加层，不能因为它
 * 读不出来就把正文弄成错误页。
 */
export function useInlineTranslation(
  bookId: string,
  chapterRef: string | null,
  enabled: boolean,
  targetLang: string,
  mode: TranslateMode,
): TranslationIndex | null {
  const [index, setIndex] = useState<TranslationIndex | null>(null);
  const [token, setToken] = useState(0);
  const timer = useRef<number | null>(null);
  /** 当前的「书 + 章」：换了才清空，事件刷新不清 */
  const scopeRef = useRef<string | null>(null);
  /** 当前索引对应的任务；换任务时必须全量重建 */
  const jobRef = useRef<string | null>(null);
  /** 已合并到的最大批次序号 */
  const maxSeqRef = useRef(-1);
  /**
   * 事件里出现过的最小序号。失败批次重试后序号不变，
   * 只按「大于最大序号」增量取会永远漏掉它——这里记下重试点，从它重新取。
   */
  const sinceFloorRef = useRef<number | null>(null);
  const indexRef = useRef<TranslationIndex | null>(null);

  useEffect(() => {
    const scope = enabled && chapterRef ? `${bookId}|${chapterRef}` : null;
    const switched = scopeRef.current !== scope;
    if (switched) {
      // 换书 / 换章 / 关掉内嵌：旧索引不能带过去
      scopeRef.current = scope;
      jobRef.current = null;
      maxSeqRef.current = -1;
      sinceFloorRef.current = null;
      indexRef.current = null;
      setIndex(null);
    }
    if (!enabled || !chapterRef) return;

    let alive = true;
    void (async () => {
      try {
        const sameJob = jobRef.current != null;
        const floor = sinceFloorRef.current;
        // 正常事件只需取新批次；重试事件（序号 ≤ 已合并的最大值）从重试点重取
        const since = sameJob
          ? floor != null
            ? Math.min(floor - 1, maxSeqRef.current)
            : maxSeqRef.current
          : undefined;

        let res: ChapterTranslation | null = await jobApi.chapterText(
          bookId,
          chapterRef,
          { target: targetLang, kind: "prose", mode },
          since,
        );
        if (!alive) return;

        /*
         * 后端可能选中了另一个任务（新任务开始接管）。这时 `since` 是按旧任务
         * 算的，会把新任务前面的批次裁掉——必须立刻无 since 重取一次。
         */
        if (res && res.job_id !== jobRef.current && since != null) {
          res = await jobApi.chapterText(bookId, chapterRef, {
            target: targetLang,
            kind: "prose",
            mode,
          });
          if (!alive) return;
        }

        if (!res) {
          jobRef.current = null;
          indexRef.current = null;
          maxSeqRef.current = -1;
          sinceFloorRef.current = null;
          setIndex(null);
          return;
        }

        const same = res.job_id === jobRef.current;
        if (same && res.batches.length === 0) return;

        if (!same) {
          maxSeqRef.current = -1;
          sinceFloorRef.current = null;
        }
        const merged = indexTranslations(res.batches, same ? indexRef.current : null);
        jobRef.current = res.job_id;
        sinceFloorRef.current = null;
        for (const batch of res.batches) {
          maxSeqRef.current = Math.max(maxSeqRef.current, batch.seq);
        }
        indexRef.current = merged;
        setIndex(merged);
      } catch {
        // 读不出来就维持上一份：附加层失败不该把正文变成错误页
        if (alive && switched) setIndex(null);
      }
    })();

    return () => {
      alive = false;
    };
  }, [bookId, chapterRef, enabled, targetLang, mode, token]);

  // 每译完一批就重取一次，但合并 1.5 秒内的事件：
  // 译文可能很大，逐批重传 IPC 会拖慢翻译本身。
  useEffect(() => {
    if (!enabled) return;
    let unlisten: (() => void) | null = null;
    void (async () => {
      try {
        unlisten = await listen<JobEvent>(JOB_EVENT, ({ payload }) => {
          // 别的书的翻译事件不该改写本任务的重试点
          const current = jobRef.current;
          if (current != null && payload?.job_id === current && typeof payload.seq === "number") {
            const floor = payload.seq;
            sinceFloorRef.current =
              sinceFloorRef.current == null
                ? floor
                : Math.min(sinceFloorRef.current, floor);
          }
          // 新任务也要刷新才会被发现（`jobRef` 为空或换了 id）
          if (timer.current != null) window.clearTimeout(timer.current);
          timer.current = window.setTimeout(() => setToken((n) => n + 1), 1500);
        });
      } catch {
        /* 浏览器 dev 模式没有 Tauri 事件系统 */
      }
    })();
    return () => {
      unlisten?.();
      if (timer.current != null) window.clearTimeout(timer.current);
    };
  }, [enabled]);

  return enabled ? index : null;
}
