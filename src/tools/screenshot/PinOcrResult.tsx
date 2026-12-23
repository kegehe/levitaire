import { useCallback, useEffect, useLayoutEffect, useRef, useState, useMemo } from "react";
import { invoke } from "@tauri-apps/api/core";
import { emit, listen } from "@tauri-apps/api/event";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { Copy, Globe, Search, X } from "lucide-react";

import { OPTIMIZE_MODES } from "../../constants/optimizeModes";
import {
  buildSearchUrl,
  DEFAULT_SEARCH_ENGINE,
  fetchSearchEngine,
  type SearchEngineId,
} from "../../constants/searchEngineConfig";
import { useAiOptimize } from "../../hooks/useAiOptimize";
import {
  applyThemePreferences,
  getStoredThemePreferences,
  subscribeThemePreferences,
} from "../../styles/themePreferences";

import "./PinOcrResult.css";

interface Payload {
  pinId: number;
  text?: string;
  error?: string;
}

const TRANSLATE_MODE = OPTIMIZE_MODES.find((m) => m.id === "translate")!;

export default function PinOcrResult() {
  // getCurrentWebviewWindow() 每次调用都返回新对象，必须 memo 化（它是 effect 的依赖）
  const win = useMemo(() => getCurrentWebviewWindow(), []);
  const [text, setText] = useState("");
  // ocrError：OCR 识别失败（结果窗口无文本可看，直接覆盖内容区）
  const [ocrError, setOcrError] = useState("");
  // actionError：翻译/搜索等后续操作的提示（保留文本区，可关闭）
  const [actionError, setActionError] = useState("");
  // 翻译结果不完整（截断/流中断）：持久提示，不随复制/搜索等操作消失
  const [incompleteNotice, setIncompleteNotice] = useState(false);
  const [searchEngine, setSearchEngine] = useState<SearchEngineId>(DEFAULT_SEARCH_ENGINE);
  const [translating, setTranslating] = useState(false);
  const translatingRef = useRef(false);
  const textBeforeTranslateRef = useRef("");
  // 上一次翻译因截断/中断而不完整时保存的原文：再次翻译必须基于原文，
  // 否则会把半截译文当成输入再翻一遍。
  const truncatedSourceRef = useRef<string | null>(null);
  // 翻译会话代次：窗口隐藏 / 新 OCR 文本到达时自增。用于让仍卡在配置查询
  // 里的 handleTranslate 提前退出 —— 这类挂起调用不在 cancel() 的管辖范围内。
  const sessionRef = useRef(0);

  // 主题接入：OCR 结果窗为常驻窗口，需在挂载时着色并订阅广播，
  // 否则主题在窗口创建后变更时不会刷新。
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

  const { optimize, cancel, isLoading, optimizedText, truncated, errorMessage, checkAiConfig } =
    useAiOptimize();

  // 中止翻译：复位本地状态并通知后端取消流式请求。
  // 窗口关闭只是隐藏、组件并不卸载，不主动取消的话后台请求会继续跑完并消耗
  // 接口额度（文字工具栏关闭时同样会 cancel）。
  const abortTranslation = useCallback(() => {
    sessionRef.current += 1;
    const truncatedSource = truncatedSourceRef.current;
    truncatedSourceRef.current = null;
    setIncompleteNotice(false);
    if (!translatingRef.current) {
      // 翻译已结束的截断译文不能留在文本框里：关闭窗口（隐藏）可能失败，
      // 或调用方即将展示新内容，此时应退回截断前的原文而不是保留半截译文。
      if (truncatedSource !== null) {
        setText(truncatedSource);
      }
      return;
    }
    translatingRef.current = false;
    setTranslating(false);
    cancel();
    // 恢复原文：窗口未真正隐藏 / 新 OCR 识别失败时，都不该让半截译文留在文本框里。
    setText(textBeforeTranslateRef.current);
  }, [cancel]);

  // 读取已配置的搜索引擎，并跟随设置窗口的变更（与文字工具栏保持一致）
  useEffect(() => {
    let disposed = false;
    fetchSearchEngine().then((e) => {
      if (!disposed) setSearchEngine(e);
    });
    const un = listen<SearchEngineId>("levitaire-search-engine-changed", (ev) => {
      if (!disposed) setSearchEngine(ev.payload);
    });
    return () => {
      disposed = true;
      un.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    const show = listen<Payload>("pin-ocr-show", ({ payload }) => {
      // 新 OCR 结果到来时若有翻译仍在进行，先取消并复位其状态：
      // 否则旧请求完成时的 effect 会把刚展示的新 OCR 文本覆盖成旧翻译结果/旧原文。
      abortTranslation();
      setText(payload.text ?? "");
      setOcrError(payload.error ?? "");
      setActionError("");
    });
    const ready = listen("pin-ocr-ready-request", () => void emit("pin-ocr-ready"));
    void emit("pin-ocr-ready");
    return () => {
      show.then((fn) => fn());
      ready.then((fn) => fn());
    };
  }, [abortTranslation]);

  // 原生标题栏的关闭按钮会销毁窗口，组件卸载后再取消就来不及了：
  // 在 close-requested 里先取消翻译，避免窗口没了请求还在跑。
  useEffect(() => {
    const unlisten = win.onCloseRequested(() => abortTranslation());
    return () => {
      unlisten.then((fn) => fn()).catch(() => {});
    };
  }, [abortTranslation, win]);

  // 监听翻译进度与结果：流式过程实时更新 text，结束后落定最终结果或报错
  useEffect(() => {
    if (!translatingRef.current) return;
    if (optimizedText !== null && isLoading) {
      setText(optimizedText);
    } else if (!isLoading) {
      translatingRef.current = false;
      setTranslating(false);
      if (errorMessage) {
        // 失败时恢复原文，避免流式翻译的残留片段留在文本框
        truncatedSourceRef.current = null;
        setIncompleteNotice(false);
        setText(textBeforeTranslateRef.current);
        setActionError(errorMessage);
      } else if (optimizedText !== null) {
        setText(optimizedText);
        setActionError("");
        // 触达输出上限或流中断时结果只是半截译文：记住原文供下次重试使用
        truncatedSourceRef.current = truncated ? textBeforeTranslateRef.current : null;
        setIncompleteNotice(truncated);
      }
    }
  }, [isLoading, optimizedText, truncated, errorMessage]);

  const copy = async () => {
    if (!text) return;
    try {
      setActionError("");
      await invoke("copy_text", { text });
    } catch (err) {
      console.error("Failed to copy OCR text:", err);
      setActionError("复制失败");
    }
  };

  const handleSearch = async () => {
    if (!text.trim()) return;
    const url = buildSearchUrl(searchEngine, text.trim());
    try {
      await invoke("open_url", { url });
    } catch (err) {
      console.error("Failed to open search:", err);
      setActionError("打开搜索链接失败");
    }
  };

  const handleTranslate = async () => {
    // 翻译进行中再次点击 → 取消并恢复原文
    if (translatingRef.current) {
      translatingRef.current = false;
      setTranslating(false);
      cancel();
      truncatedSourceRef.current = null;
      setIncompleteNotice(false);
      setText(textBeforeTranslateRef.current);
      return;
    }
    // 上一次结果不完整时，重试必须基于原文，而不是被覆盖后的半截译文
    const source = truncatedSourceRef.current ?? text;
    if (isLoading || !source.trim()) return;
    setActionError("");
    const session = sessionRef.current;
    const config = await checkAiConfig();
    // 等待配置查询期间窗口被关闭或来了新的 OCR 文本：这次翻译已经作废，
    // 不能再发起请求（否则关窗后照样消耗额度）。
    if (session !== sessionRef.current) return;
    if (!config || !config.api_key || !config.api_key.trim()) {
      setActionError("请先配置 AI 再进行翻译");
      return;
    }
    textBeforeTranslateRef.current = source;
    translatingRef.current = true;
    setTranslating(true);
    // 真正发起新请求时才清掉上一次的不完整原文与提示
    truncatedSourceRef.current = null;
    setIncompleteNotice(false);
    // 结束/取消/报错均由完成 effect（isLoading 回落）统一落定，这里无需处理
    await optimize(source, TRANSLATE_MODE).catch(() => {});
  };

  // 关闭窗口（仅隐藏）：先取消进行中的翻译，再隐藏。
  const handleClose = useCallback(() => {
    abortTranslation();
    void win.hide().catch(() => {});
  }, [abortTranslation, win]);

  return (
    <main className="pin-ocr-result" role="dialog" aria-label="OCR 结果">
      <header>
        <strong>OCR 结果</strong>
        <button type="button" aria-label="关闭" onClick={handleClose}>
          <X size={16} />
        </button>
      </header>
      {ocrError ? (
        <p className="pin-ocr-error">{ocrError}</p>
      ) : (
        <textarea
          aria-label="OCR 识别文本"
          value={text}
          onChange={(e) => {
            // 用户手动编辑后以编辑内容为准，不再回退到上一次翻译的原文
            truncatedSourceRef.current = null;
            setIncompleteNotice(false);
            setText(e.target.value);
          }}
          readOnly={translating}
          placeholder={translating ? "翻译中..." : ""}
        />
      )}
      {incompleteNotice && (
        <div className="pin-ocr-action-error" role="alert">
          <span>
            结果可能不完整（内容过长被截断或连接中断）；可在设置 → AI 配置中调大「输出上限」后重试
          </span>
        </div>
      )}
      {actionError && (
        <div className="pin-ocr-action-error" role="alert">
          <span>{actionError}</span>
          <button type="button" aria-label="关闭提示" onClick={() => setActionError("")}>
            <X size={13} />
          </button>
        </div>
      )}
      <footer>
        <button type="button" onClick={() => void copy()} disabled={!text || translating}>
          <Copy size={15} />
          复制
        </button>
        <button
          type="button"
          onClick={() => void handleSearch()}
          disabled={!text.trim() || translating}
        >
          <Search size={15} />
          搜索
        </button>
        <button
          type="button"
          onClick={() => void handleTranslate()}
          disabled={!text.trim()}
          title={translating ? "取消翻译" : "翻译"}
        >
          <Globe size={15} />
          {translating ? "取消" : "翻译"}
        </button>
      </footer>
    </main>
  );
}
