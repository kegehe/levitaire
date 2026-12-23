import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { MouseEvent as ReactMouseEvent } from "react";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { LogicalSize } from "@tauri-apps/api/dpi";
import { emit, listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import Icon from "../../components/Icon";
import { useFileShelfEnabled } from "../../hooks/useFileShelfEnabled";
import { clampWindowToWorkArea } from "../../utils/panelWindow";
import {
  applyThemePreferences,
  getStoredThemePreferences,
  subscribeThemePreferences,
} from "../../styles/themePreferences";
import "./LongCaptureControls.css";

type CaptureStatus = {
  resultId: number;
  width: number;
  height: number;
  frameCount: number;
  status: "capturing" | "partial" | "completed";
  message?: string | null;
};

type View = { kind: "capturing"; result: CaptureStatus } | { kind: "preview"; result: CaptureStatus; preview: string };

/** 控制条窗口宽度（与 utils/toolWindows.ts 创建窗口时的宽度保持一致） */
const CONTROLS_WIDTH = 300;

function LongCaptureControls() {
  // ⚠️ 必须 memo 化：getCurrentWebviewWindow() 每次返回**新对象**。capturing 阶段
  // 每 350ms 轮询一次状态（setView 新对象）→ 渲染 → win 变化 → 依赖 [win] 的监听
  // （含 long-capture-completed）反复重建，存在丢事件导致控制条卡在「正在截长图」的窗口。
  const win = useMemo(() => getCurrentWebviewWindow(), []);
  const [view, setView] = useState<View | null>(null);
  // 控制条窗口常驻，需跟随工具面板里的暂存架开关实时更新。
  const fileShelfEnabled = useFileShelfEnabled();
  const [warning, setWarning] = useState<string | null>(null);
  const [shelfMessage, setShelfMessage] = useState<string | null>(null);
  const [zoom, setZoom] = useState(1);
  const viewRef = useRef<View | null>(null);
  const controlsRef = useRef<HTMLDivElement | null>(null);
  /** 上一次下发给原生窗口的「宽:高」，重复尺寸不再下发（避免反复重排窗口）。 */
  const lastSizeRef = useRef("");
  const measuredResultIdRef = useRef<number | null>(null);
  const actionPending = useRef(false);
  // Invalidates preview loads that finish after the capture was cancelled,
  // closed, or replaced by a newer capture session.
  const previewRequestRef = useRef(0);
  viewRef.current = view;

  // 主题接入：长截图控制条/预览是常驻窗口，必须在挂载时着色并订阅广播，
  // 否则主题在窗口创建之后被修改时不会刷新，且样式会一直停在首次加载的取值上。
  useLayoutEffect(() => {
    applyThemePreferences(getStoredThemePreferences());
  }, []);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    subscribeThemePreferences()
      .then((stop) => {
        // 订阅在 resolve 前卸载时 cleanup 已跑过，拿不到 unlisten；这里自行取消。
        if (disposed) stop();
        else unlisten = stop;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const showPreview = useCallback(async (result: CaptureStatus) => {
    const requestId = ++previewRequestRef.current;
    try {
      const preview = await invoke<string>("get_long_capture_preview", { resultId: result.resultId });
      if (requestId !== previewRequestRef.current) return;
      setZoom(1);
      setView({ kind: "preview", result, preview: `data:image/png;base64,${preview}` });
      if (requestId !== previewRequestRef.current) return;
      await win.setSize(new LogicalSize(760, 560));
      await win.center();
      // 居中是相对当前显示器算的；屏幕比预览窗还小时仍会露出工作区，再夹一次
      clampWindowToWorkArea(760, 560);
    } catch (error) {
      console.error("long capture preview failed", error);
    }
  }, [win]);

  useEffect(() => {
    const unlisten = listen<CaptureStatus>("long-capture-started", ({ payload }) => {
      console.info("[long-capture] started", payload);
      previewRequestRef.current++;
      setWarning(null);
      setShelfMessage(null);
      setView({ kind: "capturing", result: payload });
    });
    const unlistenWarning = listen<{ resultId: number; message: string }>("long-capture-warning", ({ payload }) => {
      const current = viewRef.current;
      if (current?.kind === "capturing" && current.result.resultId === payload.resultId) {
        setWarning(payload.message);
      }
    });
    const unlistenDone = listen<CaptureStatus>("long-capture-completed", ({ payload }) => {
      void showPreview(payload);
    });
    const unlistenCancel = listen("long-capture-cancelled", () => {
      previewRequestRef.current++;
      // 会话已取消：清掉 view 让轮询 effect 立刻停掉，别在隐藏窗口上继续打 IPC。
      setView(null);
      setWarning(null);
      setShelfMessage(null);
      void win.hide();
    });
    const unReadyRequest = listen("long-capture-controls-ready-request", () => {
      void emit("long-capture-controls-ready");
    });
    void emit("long-capture-controls-ready");
    console.info("[long-capture] controls ready");
    return () => {
      unlisten.then((fn) => fn());
      unlistenDone.then((fn) => fn());
      unlistenWarning.then((fn) => fn());
      unlistenCancel.then((fn) => fn());
      unReadyRequest.then((fn) => fn());
    };
  }, [showPreview, win]);

  useEffect(() => {
    const unlisten = win.onCloseRequested((event) => {
      // A native close would otherwise destroy the only controls for an active
      // session, leaving the global screenshot hook and worker running.
      event.preventDefault();
      const current = viewRef.current;
      if (!current || actionPending.current) return;

      actionPending.current = true;
      previewRequestRef.current++;
      const command = current.kind === "capturing" ? "cancel_long_capture" : "discard_long_capture";
      void invoke(command, { resultId: current.result.resultId })
        .catch((error) => console.error("close long capture failed", error))
        .finally(() => {
          actionPending.current = false;
          setView(null);
          void win.hide();
        });
    });
    return () => {
      unlisten.then((fn) => fn());
    };
  }, [win]);

  const capturingResultId = view?.kind === "capturing" ? view.result.resultId : null;

  /**
   * 控制条窗口高度随内容走。
   *
   * 进行中的控制条原来被钉死在 64px，标题 / 操作说明 / 帧数进度已经占满三行；
   * 「部分结果」「滚动过快」这类警告是第四行，一定会被窗口下沿裁掉 —— 用户恰恰
   * 看不到「这张长图可能不完整」。改成：警告独占一行，窗口高度按实测内容下发。
   *
   * 面板自身必须是 height: auto（见 CSS）：一旦撑满窗口，量到的就是窗口高度，
   * 窗口只会越调越大。用 ResizeObserver 而不是只跟着 warning 变化跑一次：警告
   * 文案长短不同、换行数不同都会改高度。
   */
  useLayoutEffect(() => {
    if (capturingResultId === null) return;
    const panel = controlsRef.current;
    if (!panel) return;
    // 新一轮会话的窗口已被 toolWindows 复位成紧凑高度，旧的去重值不能再用。
    if (measuredResultIdRef.current !== capturingResultId) {
      measuredResultIdRef.current = capturingResultId;
      lastSizeRef.current = "";
    }
    const resizeToContent = () => {
      // 用 offsetHeight 而不是只读 rect：入场动画（long-capture-enter）带 scale，
      // rect 会把高度量小 1~2px，进而把窗口也设小。rect 只作为无布局环境的兜底。
      const height = Math.max(
        panel.offsetHeight,
        Math.ceil(panel.getBoundingClientRect().height),
      );
      // 0 = 还没布局（测试环境不做布局），此时下发会把窗口压成一条
      if (height <= 0) return;
      const size = `${CONTROLS_WIDTH}:${height}`;
      if (size === lastSizeRef.current) return;
      lastSizeRef.current = size;
      // 长截图是 BitBlt 抓屏：控制条摆在选区上方时，往下长会压进选区并被截进成片。
      // 后端按"新高度"重新摆位（上方就从下沿往上顶），所以必须在改尺寸之前发出去 ——
      // 顺序反过来，中间会有一帧压在选区上。
      void invoke("reposition_long_capture_controls", { height }).catch(() => {});
      win
        .setSize(new LogicalSize(CONTROLS_WIDTH, height))
        .catch((error) => console.error("调整长截图控制条尺寸失败:", error));
      // 控制条贴在选区下沿/屏幕底部时，变高后必须夹回工作区（约定：每次 setSize 后 clamp）
      clampWindowToWorkArea(CONTROLS_WIDTH, height);
    };
    resizeToContent();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(resizeToContent);
    observer.observe(panel);
    return () => observer.disconnect();
    // warning 也在依赖里：ResizeObserver 缺失时（老 WebView）只有它变化能触发重新量高。
  }, [capturingResultId, warning, win]);

  // 只在 resultId 变化时重建轮询。依赖整个 view 会让每次状态回写都拆掉并重开
  // 一个 interval（周期被拉长到 350ms + IPC + 渲染）；inFlight 再挡掉慢 IPC 的叠加。
  useEffect(() => {
    if (capturingResultId === null) return;
    let inFlight = false;
    let requestToken = 0;
    let resetTimer: number | undefined;
    const timer = window.setInterval(() => {
      if (inFlight) return;
      const token = ++requestToken;
      inFlight = true;
      // 状态查询正常是毫秒级；5s 未返回说明 invoke 卡住了，强制放行下一轮，
      // 避免一次永不 settle 的请求把轮询永久停住。
      resetTimer = window.setTimeout(() => {
        if (token === requestToken) inFlight = false;
      }, 5000);
      invoke<CaptureStatus>("get_long_capture_status", { resultId: capturingResultId })
        .then((result) =>
          setView((current) =>
            current?.kind === "capturing" && current.result.resultId === capturingResultId
              ? { ...current, result }
              : current,
          ),
        )
        .catch(() => {})
        .finally(() => {
          if (token !== requestToken) return;
          inFlight = false;
          if (resetTimer !== undefined) {
            window.clearTimeout(resetTimer);
            resetTimer = undefined;
          }
        });
    }, 350);
    return () => {
      window.clearInterval(timer);
      if (resetTimer !== undefined) window.clearTimeout(resetTimer);
    };
  }, [capturingResultId]);

  const stop = async () => {
    if (!view || view.kind !== "capturing" || actionPending.current) return;
    actionPending.current = true;
    try {
      await invoke<CaptureStatus>("stop_long_capture", { resultId: view.result.resultId });
    } catch (error) {
      console.error("stop long capture failed", error);
    } finally {
      actionPending.current = false;
    }
  };

  const cancel = async () => {
    if (!view || actionPending.current) return;
    actionPending.current = true;
    try {
      await invoke("cancel_long_capture", { resultId: view.result.resultId });
    } catch (error) {
      console.error("cancel long capture failed", error);
    } finally {
      actionPending.current = false;
    }
  };

  const putOnShelf = async () => {
    if (!view || view.kind !== "preview" || actionPending.current) return;
    actionPending.current = true;
    try {
      await invoke("shelf_add_png", { data: view.preview, name: "截图.png" });
      setShelfMessage(null);
    } catch (error) {
      console.error("shelf long capture failed", error);
      setShelfMessage(typeof error === "string" ? error : "放入暂存架失败");
    } finally {
      actionPending.current = false;
    }
  };

  const save = async () => {
    if (!view || view.kind !== "preview" || actionPending.current) return;
    actionPending.current = true;
    // 重新发起保存时先清掉上一次的旧错误/提示，避免取消对话框后仍残留错误
    setShelfMessage(null);
    try {
      let saved: boolean;
      try {
        saved = await invoke<boolean>("save_long_capture", { resultId: view.result.resultId });
      } catch (error) {
        console.error("save long capture failed", error);
        setShelfMessage(typeof error === "string" ? error : "保存长截图失败");
        return;
      }
      // The native save dialog returns false when the user cancels. Keep the
      // preview open in that case so the capture is still available.
      if (!saved) return;
      try {
        await close();
      } catch (error) {
        // 保存已成功，关闭/隐藏预览失败不能误报成保存失败
        console.error("close long capture preview failed", error);
        setShelfMessage(typeof error === "string" ? error : "关闭预览失败");
      }
    } finally {
      actionPending.current = false;
    }
  };

  const copy = async () => {
    if (!view || view.kind !== "preview" || actionPending.current) return;
    actionPending.current = true;
    try {
      await invoke("clipboard_set_long_capture", { resultId: view.result.resultId });
    } catch (error) {
      console.error("copy long capture failed", error);
    } finally {
      actionPending.current = false;
    }
  };

  const changeZoom = (delta: number) => {
    setZoom((current) => Math.min(3, Math.max(0.5, Math.round((current + delta) * 100) / 100)));
  };

  const resetZoom = () => setZoom(1);

  const startPreviewDrag = (event: ReactMouseEvent<HTMLDivElement>) => {
    if (event.button !== 0 || (event.target as HTMLElement).closest("button")) return;
    event.preventDefault();
    void win.startDragging().catch((error) => console.error("Failed to drag long capture preview:", error));
  };

  const close = async () => {
    if (!view) return;
    previewRequestRef.current++;
    await invoke("discard_long_capture", { resultId: view.result.resultId }).catch(() => {});
    await win.hide();
    setWarning(null);
    setShelfMessage(null);
    setView(null);
  };

  if (!view) return null;
  const result = view.result;
  if (view.kind === "capturing") {
    return (
      <div ref={controlsRef} className="long-capture-controls" role="toolbar" aria-label="长截图控制">
        <div className="long-capture-main">
          <span className="long-capture-dot" />
          <span className="long-capture-count" title={result.message ?? undefined}>
            <strong>正在截长图</strong>
            <span className="long-capture-instruction">滚动页面后点击完成</span>
            <span className="long-capture-progress">
              {result.status === "partial" ? "部分结果 · " : ""}
              {result.frameCount} 帧 · {result.height}px
            </span>
          </span>
          <button className="long-capture-action" onClick={stop} title="完成长截图" aria-label="完成长截图">
            <Icon name="Check" size={15} />
            <span>完成</span>
          </button>
          <button className="long-capture-action" onClick={cancel} title="取消长截图" aria-label="取消长截图">
            <Icon name="X" size={15} />
            <span>取消</span>
          </button>
        </div>
        {/* 警告独占一行：塞进上面那三行文案里的话，它必然是第四行，会被窗口下沿裁掉 */}
        {warning && (
          <div className="long-capture-warning" role="status">
            {warning}
          </div>
        )}
      </div>
    );
  }
  return (
    <div className="long-capture-preview" role="dialog" aria-label="长截图预览">
      <div className="long-capture-preview-header" onMouseDown={startPreviewDrag}>
        <span className="long-capture-preview-title">{result.width} × {result.height}</span>
        <div className="long-capture-zoom-actions" aria-label="缩放控制">
          <button
            onClick={() => changeZoom(-0.25)}
            title="缩小"
            aria-label="缩小"
            disabled={zoom <= 0.5}
          >
            <Icon name="ZoomOut" size={15} />
          </button>
          <span className="long-capture-zoom-value" aria-live="polite">{Math.round(zoom * 100)}%</span>
          <button
            onClick={() => changeZoom(0.25)}
            title="放大"
            aria-label="放大"
            disabled={zoom >= 3}
          >
            <Icon name="ZoomIn" size={15} />
          </button>
          <button onClick={resetZoom} title="重置缩放" aria-label="重置缩放" disabled={zoom === 1}>
            <Icon name="RotateCcw" size={15} />
          </button>
        </div>
        <button onClick={close} title="关闭" aria-label="关闭"><Icon name="X" size={16} /></button>
      </div>
      <div className="long-capture-image-wrap">
        <img
          src={view.preview}
          alt="长截图预览"
          style={{
            width: `${Math.max(1, Math.round(result.width * zoom))}px`,
            maxWidth: "none",
          }}
        />
      </div>
      {(shelfMessage || result.message) && (
        <p className="long-capture-message">{shelfMessage ?? result.message}</p>
      )}
      <div className="long-capture-actions">
        <button onClick={copy} title="复制图片" aria-label="复制图片"><Icon name="Copy" size={15} /></button>
        {fileShelfEnabled && (
          <button onClick={putOnShelf} title="放入暂存架" aria-label="放入暂存架">
            <Icon name="FolderOpen" size={15} />
          </button>
        )}
        <button onClick={save} title="保存图片" aria-label="保存图片"><Icon name="Download" size={15} /></button>
      </div>
    </div>
  );
}

export default LongCaptureControls;
