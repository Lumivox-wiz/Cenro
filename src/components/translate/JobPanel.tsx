import { useEffect, useState } from "react";
import { ArrowLeft, Languages, Loader2, Trash2, X } from "lucide-react";
import { errorText, jobApi, type JobBatchText, type JobSummary, type WorkerStatus } from "../../api";
import {
  JOB_STATUS_LABEL,
  isActiveJob,
  jobPercent,
  scopeLabel,
} from "../../lib/jobs";
import { useFocusTrap } from "../../lib/useFocusTrap";

interface Props {
  open: boolean;
  onClose: () => void;
  jobs: JobSummary[];
  worker: WorkerStatus | null;
  /** 列表里只显示书名，任务表存的是 book_id */
  bookTitle: (id: string) => string;
  /** 任何改动之后重新拉一次——进度会被事件覆盖，但 finished_at 只有查库才有 */
  onChanged: () => void | Promise<void>;
  /** 导出这本书的双语 EPUB。App 层负责挑目录与提示结果 */
  onExport: (jobId: string) => Promise<void>;
}

/**
 * 翻译任务面板。
 *
 * 两个视图：任务列表，以及「读译文」。没有第三个——批次级的细节（attempts、
 * error_class）只在失败时以一句话露出来，不当成可点的诊断面板：
 * 用户要的是「这一章译好了没有、译出来是什么」，不是重试计数。
 *
 * 关闭时整棵卸载（App 里条件渲染），所以焦点陷阱与 Esc 都是干净的。
 */
export default function JobPanel({
  open,
  onClose,
  jobs,
  worker,
  bookTitle,
  onChanged,
  onExport,
}: Props) {
  const trap = useFocusTrap(open);
  const [busy, setBusy] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [reading, setReading] = useState<{ job: JobSummary; batches: JobBatchText[] } | null>(null);
  const [readingBusy, setReadingBusy] = useState(false);
  const [showSource, setShowSource] = useState(false);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (reading) {
        setReading(null);
        e.stopPropagation();
      } else {
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, reading, onClose]);

  const act = async (job: JobSummary, action: "pause" | "resume" | "cancel" | "retry") => {
    setBusy(job.id);
    setNotice(null);
    try {
      await jobApi.act(job.id, action);
      await onChanged();
    } catch (e) {
      setNotice(errorText(e));
    } finally {
      setBusy(null);
    }
  };

  /** 从任一任务卡片导出都是整本书：后端按它的 book_id 汇总所有任务 */
  const exportBilingual = async (job: JobSummary) => {
    setBusy(job.id);
    try {
      await onExport(job.id);
    } finally {
      setBusy(null);
    }
  };

  const remove = async (job: JobSummary) => {
    setBusy(job.id);
    setNotice(null);
    try {
      const out = await jobApi.remove(job.id);
      // 还有任务在跑：行没删，只是置了墓碑。照实说，不要假装删成功。
      if (!out.deleted) setNotice("任务正在收尾，译文丢不了。等它收工后再删一次。");
      await onChanged();
    } catch (e) {
      setNotice(errorText(e));
    } finally {
      setBusy(null);
    }
  };

  const openText = async (job: JobSummary) => {
    setReadingBusy(true);
    setNotice(null);
    try {
      const batches = await jobApi.text(job.id);
      setReading({ job, batches });
    } catch (e) {
      setNotice(errorText(e));
    } finally {
      setReadingBusy(false);
    }
  };

  const halted = worker?.state === "halted";
  // 在这里取出来：JSX 里 `reading ? … : 列表` 已经把 reading 收窄成 null，
  // 直接在列表分支里读 `reading?.job` 会被推断成 never
  const readingJobId = reading?.job.id ?? null;

  return (
    <>
      <div className="job-scrim" onClick={onClose} aria-hidden="true" />
      <aside
        className="drawer glass job-panel"
        role="dialog"
        aria-modal="true"
        aria-label="翻译任务"
        ref={trap as React.RefObject<HTMLElement | null>}
      >
        <div className="drawer-head">
          {reading ? (
            <button className="job-back" onClick={() => setReading(null)}>
              <ArrowLeft size={16} strokeWidth={2} aria-hidden="true" />
              返回
            </button>
          ) : (
            <span className="drawer-title">翻译任务</span>
          )}
          <button className="icon-btn" onClick={onClose} aria-label="关闭翻译任务">
            <X size={20} strokeWidth={2} />
          </button>
        </div>

        <div className="drawer-body job-body">
          {halted && (
            <div className="job-halt" role="alert">
              <strong>翻译已停下</strong>
              <p>{worker?.message ?? "数据库写入失败，任务暂时跑不动。"}</p>
              <p className="job-halt-hint">
                腾出磁盘空间后重开应用，任务会从断点继续；已译好的部分都在。
              </p>
            </div>
          )}

          {notice && (
            <div className="job-notice" role="status">
              {notice}
            </div>
          )}

          {reading ? (
            <ReadingView
              job={reading.job}
              batches={reading.batches}
              bookTitle={bookTitle}
              showSource={showSource}
              onToggleSource={setShowSource}
            />
          ) : jobs.length === 0 ? (
            <div className="job-empty">
              <Languages size={28} strokeWidth={1.6} aria-hidden="true" />
              <p>还没有翻译任务</p>
              <span>
                在阅读页点顶栏的翻译按钮，把当前这一章排进队列。这里会显示进度，
                译完可以在面板里直接读。
              </span>
            </div>
          ) : (
            <ul className="job-list">
              {jobs.map((job) => {
                const pct = jobPercent(job);
                const pending = busy === job.id || (readingBusy && readingJobId === job.id);
                return (
                  <li key={job.id} className="job-card" data-status={job.status}>
                    <div className="job-card-head">
                      <div className="job-card-title">
                        <span className="job-book">{bookTitle(job.book_id)}</span>
                        <span className="job-scope">{scopeLabel(job.scope_key)}</span>
                      </div>
                      <span className="job-chip" data-status={job.status}>
                        {JOB_STATUS_LABEL[job.status]}
                      </span>
                    </div>

                    <div
                      className="job-meter"
                      role="progressbar"
                      aria-valuemin={0}
                      aria-valuemax={100}
                      aria-valuenow={pct}
                      aria-label={`${job.completed} / ${job.total} 批`}
                    >
                      <span style={{ width: `${pct}%` }} />
                    </div>

                    <div className="job-meta">
                      <span>
                        {job.completed} / {job.total} 批
                      </span>
                      {job.failed > 0 && <span className="job-failed">{job.failed} 批失败</span>}
                      {isActiveJob(job) && job.status === "running" && (
                        <span className="job-live">正在翻</span>
                      )}
                    </div>

                    {job.last_error && <p className="job-error">{job.last_error}</p>}

                    <div className="job-actions">
                      {job.status === "running" && (
                        <button className="btn btn-ghost" disabled={pending} onClick={() => void act(job, "pause")}>
                          暂停
                        </button>
                      )}
                      {job.status === "paused" && (
                        <button className="btn btn-ghost" disabled={pending} onClick={() => void act(job, "resume")}>
                          继续
                        </button>
                      )}
                      {job.status === "failed" && (
                        <button className="btn btn-ghost" disabled={pending} onClick={() => void act(job, "retry")}>
                          重试失败批次
                        </button>
                      )}
                      {(job.status === "running" || job.status === "paused" || job.status === "queued") && (
                        <button className="btn btn-ghost" disabled={pending} onClick={() => void act(job, "cancel")}>
                          取消
                        </button>
                      )}
                      {job.completed > 0 && (
                        <button className="btn btn-ghost" onClick={() => void openText(job)}>
                          读译文
                        </button>
                      )}
                      {job.completed > 0 && (
                        <button
                          className="btn btn-ghost"
                          disabled={pending}
                          onClick={() => void exportBilingual(job)}
                          title="导出这本书所有任务里译完的章节，生成一本新的双语 EPUB"
                        >
                          导出双语
                        </button>
                      )}
                      <button
                        className="btn btn-ghost job-danger"
                        disabled={pending}
                        onClick={() => void remove(job)}
                        aria-label="删除任务"
                      >
                        <Trash2 size={14} strokeWidth={2} aria-hidden="true" />
                        删除
                      </button>
                      {pending && <Loader2 className="job-spin" size={14} aria-hidden="true" />}
                    </div>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      </aside>
    </>
  );
}

function ReadingView({
  job,
  batches,
  bookTitle,
  showSource,
  onToggleSource,
}: {
  job: JobSummary;
  batches: JobBatchText[];
  bookTitle: (id: string) => string;
  showSource: boolean;
  onToggleSource: (value: boolean) => void;
}) {
  return (
    <div className="job-reading">
      <div className="job-reading-meta">
        <span>
          {bookTitle(job.book_id)} · {scopeLabel(job.scope_key)}
        </span>
        <label className="job-toggle">
          <input
            type="checkbox"
            checked={showSource}
            onChange={(e) => onToggleSource(e.target.checked)}
          />
          对照原文
        </label>
      </div>

      {batches.map((batch) => {
        if (batch.translated.length === 0) {
          return (
            <section key={batch.seq} className="job-batch" data-status={batch.status}>
              <p className="job-batch-note">
                {batch.status === "failed"
                  ? (batch.last_error ?? "这一批没翻出来。")
                  : "这一批还没翻到。"}
              </p>
            </section>
          );
        }
        return (
          <section key={batch.seq} className="job-batch" data-status={batch.status}>
            {batch.translated.map((text, i) => (
              <div className="job-pair" key={`${batch.seq}-${i}`}>
                <p className="job-target">{text || "（这一行没翻出来）"}</p>
                {showSource && batch.source[i] && <p className="job-source">{batch.source[i]}</p>}
              </div>
            ))}
          </section>
        );
      })}

      {job.status !== "completed" && (
        <p className="job-reading-foot">
          任务还没跑完，这里显示的是已经译好的部分。
        </p>
      )}
    </div>
  );
}
