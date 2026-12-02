import { useEffect, useId, useRef, type ReactNode } from "react";
import Icon from "./Icon";
import "./ConfirmDialog.css";

interface ConfirmDialogProps {
  open: boolean;
  title: string;
  /** 说明文案，支持带加粗等富文本（如「其中 <b>2 个副本</b>将被删除」）。 */
  description?: ReactNode;
  confirmLabel?: string;
  cancelLabel?: string;
  /** 破坏性操作时确认按钮呈危险红，默认焦点落在「取消」上（Enter 不会误执行）。 */
  danger?: boolean;
  /**
   * 确认按钮暂不可用时的原因。设置后确认按钮禁用，并把原因写在卡片里 ——
   * 让用户看到"为什么点不了"，而不是点完才弹红字。
   */
  confirmDisabledReason?: string;
  onConfirm: () => void;
  onCancel: () => void;
}

/**
 * 项目统一的确认弹窗（替代浏览器原生 confirm / alert / prompt——那些在 WebView2 里
 * 是无样式系统弹窗，主题与明暗模式都不受控）。
 *
 * 交互约定：
 * - 打开时焦点在「取消」上（danger 尤其如此），Enter / 空格激活的是**焦点所在按钮**
 *   （原生行为）——连按 Enter 只会取消，不会误执行破坏性操作；
 * - Esc 取消（捕获阶段处理，抢在页面级 keydown 之前）；点遮罩取消；Tab 在卡片内循环；
 * - 关闭后把焦点还给打开它的那个元素（触发按钮），键盘用户不会掉回窗口开头；
 * - 说明与「为什么点不了」都通过 aria-describedby 挂在弹窗上，读屏能听到后果与原因；
 * - 明暗主题走 token，浮层阴影用自包含字面值（不引用 --shadow-*，运行时是大投影）。
 */
export default function ConfirmDialog({
  open,
  title,
  description,
  confirmLabel = "确认",
  cancelLabel = "取消",
  danger = false,
  confirmDisabledReason,
  onConfirm,
  onCancel,
}: ConfirmDialogProps) {
  const cancelRef = useRef<HTMLButtonElement | null>(null);
  const cardRef = useRef<HTMLDivElement | null>(null);
  const descId = useId();
  const noteId = useId();
  const describedBy =
    [description != null ? descId : null, confirmDisabledReason ? noteId : null]
      .filter(Boolean)
      .join(" ") || undefined;

  // 打开时把焦点放到「取消」：Enter / 空格按原生按钮行为落在取消上，不会误删；
  // 关闭时把焦点还给触发元素（它通常仍在 DOM 里），否则键盘用户会掉回窗口开头。
  // 只依赖 open——回调身份每次渲染都会变，混进依赖会让 effect 重跑、把用户
  // Tab 到「确认」上的焦点强行拽回「取消」（弹窗打开期间条目刷新就会触发）。
  useEffect(() => {
    if (!open) return;
    const previous = document.activeElement;
    cancelRef.current?.focus();
    return () => {
      if (previous instanceof HTMLElement && previous.isConnected) previous.focus();
    };
  }, [open]);

  useEffect(() => {
    if (!open) return;
    // 捕获阶段监听：抢在页面级 keydown（如暂存架排序的 Esc）之前处理。
    // 有意不接管 Enter：焦点按钮的原生激活行为就是正确语义，全局 Enter→确认
    // 会在焦点位于「取消」时误执行破坏性操作。
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        onCancel();
        return;
      }
      if (event.key === "Tab") {
        // 跳过禁用钮：对 disabled 元素 focus() 是空操作，放进循环会让 Tab 静默失灵
        const buttons = Array.from(
          cardRef.current?.querySelectorAll<HTMLButtonElement>("button:not(:disabled)") ?? [],
        );
        if (buttons.length === 0) return;
        event.preventDefault();
        const index = buttons.indexOf(document.activeElement as HTMLButtonElement);
        const next = event.shiftKey
          ? (index - 1 + buttons.length) % buttons.length
          : (index + 1) % buttons.length;
        buttons[next].focus();
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [open, onCancel, onConfirm]);

  if (!open) return null;
  return (
    <div className="confirm-dialog-veil" onPointerDown={onCancel} role="presentation">
      <div
        ref={cardRef}
        className={`confirm-dialog-card${danger ? " is-danger" : ""}`}
        role="alertdialog"
        aria-modal="true"
        aria-label={title}
        aria-describedby={describedBy}
        onPointerDown={(event) => event.stopPropagation()}
      >
        <span className="confirm-dialog-icon" aria-hidden="true">
          <Icon name="AlertCircle" size={20} />
        </span>
        <p className="confirm-dialog-title">{title}</p>
        {description != null && (
          <p id={descId} className="confirm-dialog-desc">
            {description}
          </p>
        )}
        {confirmDisabledReason && (
          // role="status"：弹窗开着时任务才开始跑（busy 变真）也要播报一次原因
          <p id={noteId} className="confirm-dialog-note" role="status">
            {confirmDisabledReason}
          </p>
        )}
        <div className="confirm-dialog-actions">
          <button type="button" ref={cancelRef} className="confirm-dialog-btn" onClick={onCancel}>
            {cancelLabel}
          </button>
          <button
            type="button"
            className={`confirm-dialog-btn is-confirm${danger ? " is-danger" : ""}`}
            disabled={Boolean(confirmDisabledReason)}
            onClick={onConfirm}
          >
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
