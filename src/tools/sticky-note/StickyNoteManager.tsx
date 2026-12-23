import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { LogicalSize } from "@tauri-apps/api/dpi";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import Icon from "../../components/Icon";
import ToolIcon from "../../components/ToolIcon";
import {
  applyThemePreferences,
  getStoredThemePreferences,
  subscribeThemePreferences,
} from "../../styles/themePreferences";
import { persistWindowPositionOnMove } from "../../utils/windowPosition";
import { clampWindowToWorkArea } from "../../utils/panelWindow";
import { getNoteColor, stripImgTokens } from "./constants";
import "./StickyNoteManager.css";

/**
 * 管理窗几何：面板定宽，高度随内容。
 *
 * ⚠️ 两侧必须同步（改动一处就要改另一处）：
 *   1. CSS `.snm-window { padding: 14px 14px 28px }`（= 下面三个留白）；
 *   2. 本文件的常量（把面板实测高度换算成窗口高度）。
 * 反面清单：Rust `commands/sticky.rs` 里**不能**再出现写死尺寸的 `set_size`（会把这里
 * 算好的高度在显示瞬间打回固定值）；CSS 里**不能**给 `.snm-window` / `.snm-panel` 写
 * `height: 100vh/100%`（面板撑满窗口 → 实测高度 = 窗口高度 → 越测越大）。
 * 面板宽 332 = 窗口宽 360 − 左右留白各 14。
 */
const MANAGER_PANEL_WIDTH = 332;
/** 投影留白：`.snm-panel` 的 box-shadow 是 `0 12px 28px` —— 左右各需 14，底部需要
 *  12 + 14 = 26（取 28 留一点余量），顶部取与左右同值让面板在窗口里视觉居中。 */
const MANAGER_MARGIN_X = 14;
const MANAGER_MARGIN_TOP = 14;
const MANAGER_MARGIN_BOTTOM = 28;
const MANAGER_WINDOW_WIDTH = MANAGER_PANEL_WIDTH + MANAGER_MARGIN_X * 2;

interface StickyNote {
  id: string;
  content: string;
  colorId: string;
  visible: boolean;
  createdAt: string;
  updatedAt: string;
}

/**
 * 后端启动提示。`readonly` 决定它是不是「读取失败」：
 * 内容损坏已备份（可继续写入）只是信息，不能把管理窗卡进错误态。
 */
interface StickyStorageNotice {
  message: string;
  readonly: boolean;
}

/**
 * 动作失败提示。`key` 标识「哪个动作」：命令 + 目标便签 id。
 * 同一命令作用在不同便签上是两件事 —— 收起 A 失败后，收起 B 成功不能替 A 说已经好了。
 */
interface ActionFailure {
  key: string;
  message: string;
  /** 目标便签 id（无目标动作为空）：列表刷新后目标已不存在时据此清掉过期横幅 */
  target?: string;
  /** 批量动作的部分失败项：这些便签都不再「已收起」后警告自动撤掉 */
  failedIds?: string[];
  /** `failedIds` 中回滚 visible=false 也失败的：数据上仍是已贴在桌面，不能据此撤警告 */
  rollbackFailedIds?: string[];
  /** 部分失败项数量变化（重试成功 / 被删除）后重新生成横幅文案 */
  renderFailed?: (count: number) => string;
  /**
   * 当单张动作失败覆盖了之前的批量警告时，记下原批量警告的 key：单张错误解决后
   * 恢复成批量警告继续跟踪未解决的失败项，不能把清单丢掉或把文案留在单张错误上。
   */
  failedKey?: string;
  /** 挂出提示时递增的动作结算序号（见 refresh 的过期快照守卫） */
  settledSeq?: number;
  /** 每次失败自增：同一动作重复失败时文案可能逐字相同，换 key 让 alert 重新播报 */
  serial: number;
  /** 失败原因是「便利贴工具已禁用」：管理窗重新显示时可直接清掉这条已不成立的状态 */
  disabled?: boolean;
}

/** 批量动作「成功但只做了一部分」时挂横幅的内容 */
interface ActionResultWarning {
  message: string;
  failedIds?: string[];
  rollbackFailedIds?: string[];
  renderFailed?: (count: number) => string;
}

/** 一次会改存储 / 窗口的动作。`target` 用于区分同一命令作用在不同便签上。 */
interface ActionRunOptions {
  /** 失败提示里的动作名，如「新建便利贴」 */
  label: string;
  command: string;
  args?: Record<string, unknown>;
  /** 目标便签 id：命令 + id 才是「同一个动作」 */
  target?: string;
  /** 展示用目标名（便签首行），让横幅点名是哪一张 */
  caption?: string;
  /**
   * 成功后的返回值检查：返回提示文案则挂横幅（如批量唤出只出来一部分）。
   * 后端对单张建窗失败不抛错、只返回实际张数，光看 resolve/reject 发现不了。
   */
  checkResult?: (result: unknown) => ActionResultWarning | null;
  /** 成功后由本次结果确认已解决的便签 id（如批量唤出实际显示出来的便签） */
  clearedNoteIds?: (result: unknown) => string[];
}

function formatTime(iso?: string): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

/** 把未知错误转成给用户看的短句（与单张便签窗 errorDetail 同一措辞，后端命令返回的就是字符串） */
function errorDetail(error: unknown): string {
  if (typeof error === "string" && error) return error;
  const message = (error as { message?: string } | null)?.message;
  return message && message.length > 0 ? message : "请重试";
}

/** 批量命令的返回值：确认已显示的 id、建窗失败的 id、其中未被回滚为收起的 id */
interface BulkShowResultShape {
  shownIds: string[];
  failed: string[];
  rollbackFailed: string[];
}

/** 从批量命令的返回值里取失败 / 成功 id；旧格式 / 非对象返回 null（不误报） */
function bulkResultFrom(result: unknown): BulkShowResultShape | null {
  if (!result || typeof result !== "object") return null;
  const failed = (result as { failed?: unknown }).failed;
  if (!Array.isArray(failed)) return null;
  const shownIds = (result as { shownIds?: unknown }).shownIds;
  const rollbackFailed = (result as { rollbackFailed?: unknown }).rollbackFailed;
  return {
    shownIds: Array.isArray(shownIds)
      ? shownIds.filter((id): id is string => typeof id === "string")
      : [],
    failed: failed.filter((id): id is string => typeof id === "string"),
    rollbackFailed: Array.isArray(rollbackFailed)
      ? rollbackFailed.filter((id): id is string => typeof id === "string")
      : [],
  };
}

/**
 * 按字素簇截断：emoji（含 ZWJ 组合，如家庭 emoji）不会被从中间切开。
 * 环境不支持 `Intl.Segmenter` 时退回按码点截断（仍优于按 UTF-16 码元）。
 */
function truncateCaption(text: string, limit: number): string {
  type SegmenterCtor = new (
    locales?: string,
    options?: { granularity: "grapheme" },
  ) => { segment(input: string): Iterable<{ segment: string }> };
  const Segmenter = (Intl as unknown as { Segmenter?: SegmenterCtor }).Segmenter;
  const pieces = Segmenter
    ? Array.from(
        new Segmenter(undefined, { granularity: "grapheme" }).segment(text),
        (part) => part.segment,
      )
    : Array.from(text);
  return pieces.length > limit ? `${pieces.slice(0, limit).join("")}…` : text;
}

function StickyNoteManager() {
  // getCurrentWebviewWindow() 每次调用返回新对象，仅取首次值保证拖拽回调引用稳定
  const winRef = useRef(getCurrentWebviewWindow());
  const win = winRef.current;
  const panelRef = useRef<HTMLElement | null>(null);
  // 已下发的窗口尺寸（w:h）。重复下发同一尺寸会让窗口反复重排，故先去重。
  const lastWindowSizeRef = useRef("");
  const [notes, setNotes] = useState<StickyNote[]>([]);
  const [loading, setLoading] = useState(true);
  // 读取失败的原因。**非空时 `notes` 不是"没有便签"的意思**，界面必须说"读取失败"：
  // 照旧走空状态会显示成「还没有便利贴」，用户会以为便签被清空了（磁盘上其实还在）。
  const [loadError, setLoadError] = useState<string | null>(null);
  // 非致命提示（如文件损坏已备份、本次从空列表开始）。store 仍可写入，
  // 不能沿用 loadError —— 那会把可正常使用的状态显示成读取失败，重试也永远不会好。
  const [storageNotice, setStorageNotice] = useState<string | null>(null);
  // 动作级失败（新建 / 唤出 / 收起 / 删除 / 批量操作）。与 loadError 分开：
  // 列表读得出来、只是这次写入失败（只读、磁盘满、权限变化、窗口创建失败），
  // 静默吞掉会让用户以为操作生效，刷新列表后才发现便签没变。
  const [actionError, setActionError] = useState<ActionFailure | null>(null);
  // 每个动作（命令 + 目标）的最新尝试序号，按动作分开计而不是全局：
  // 同一动作只有最新一次尝试能改界面 —— 旧尝试晚到的成功不能抹掉后一次失败，
  // 旧尝试晚到的失败也不能把刚清掉（或被成功覆盖）的横幅重新挂出来。
  // 别的动作的成功与它无关，不清它挂出的提示；失败则显示最新一条（横幅只有一个槽位）。
  const actionLatestRef = useRef(new Map<string, number>());
  // 失败横幅的播报序号（见 ActionFailure.serial）
  const actionErrorSerialRef = useRef(0);
  // 事件监听注册失败标记：失败后收不到 sticky-notes-changed，动作成功后需主动刷新兜底
  const listenerUnavailableRef = useRef(false);
  // 动作结算序号：刷新若在动作完成前就已发出，它拿到的列表可能是动作前的快照，
  // 不能用来撤销 / 收窄刚挂出的提示（挂载时恢复与首次刷新并行最容易撞上）。
  const actionSettleSeqRef = useRef(0);
  // 列表刷新的请求序号：`sticky-notes-changed` 事件可能连发，早发出的请求
  // 晚回来会把新列表覆盖成旧值。只让最后一次落地。
  const refreshSeqRef = useRef(0);
  // 删除二次确认：记录当前待确认删除的便利贴 id，3 秒内再次点击才真正删除
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const confirmTimerRef = useRef<number | null>(null);

  /** 退出删除确认态（清理倒计时） */
  const cancelConfirmDelete = useCallback(() => {
    if (confirmTimerRef.current !== null) {
      window.clearTimeout(confirmTimerRef.current);
      confirmTimerRef.current = null;
    }
    setConfirmDeleteId(null);
  }, []);

  // 卸载时清理倒计时
  useEffect(() => {
    return () => {
      if (confirmTimerRef.current !== null) window.clearTimeout(confirmTimerRef.current);
    };
  }, []);

  // 列表刷新后目标已不存在（如在便签窗被删）时，兜底退出确认态
  useEffect(() => {
    if (confirmDeleteId !== null && !notes.some((note) => note.id === confirmDeleteId)) {
      cancelConfirmDelete();
    }
  }, [notes, confirmDeleteId, cancelConfirmDelete]);

  // 独立窗口：手动应用并订阅主题
  useLayoutEffect(() => {
    applyThemePreferences(getStoredThemePreferences());
  }, []);
  useEffect(() => {
    const un = subscribeThemePreferences();
    return () => {
      un.then((fn) => fn());
    };
  }, []);

  /**
   * 窗口高度随内容走。
   *
   * 面板高度本来就是可变的：空状态只有图标 + 一行字 + 一个小按钮，便签多时由
   * `.snm-list` 的 max-height 收口。窗口却是固定尺寸的无边框窗，所以必须把
   * 「面板实测高度 + 上下投影留白」写回窗口 —— 否则内容少时窗口照旧很高，空状态
   * 被 flex 居中推到一大片空白中央（旧版固定 560 就是这样）。
   *
   * 面板自身不能是 height: 100%（见 CSS）：那样测出来的高度就是窗口高度，窗口只会
   * 越调越大。这里量的是面板的自然高度，窗口尺寸反过来不影响它，所以不会震荡。
   * 用 ResizeObserver 而不是只跟着 notes 变化跑一次：便签预览换行、摘要行增减、
   * 删除确认文案变长都会改高度。
   *
   * 加载态（只有一行「加载中…」）刻意不量：那时量出来会把窗口先压成一条窄窗，数据
   * 一到再弹回来，开窗时能看见两次跳变。让窗口停在创建时的占位高度，只跳一次。
   */
  useLayoutEffect(() => {
    if (loading) return;
    const panel = panelRef.current;
    if (!panel) return;
    const resizeToContent = () => {
      const panelHeight = Math.ceil(panel.getBoundingClientRect().height);
      // 0 = 还没布局（测试环境不做布局），此时下发会把窗口压成一条
      if (panelHeight <= 0) return;
      const windowHeight = panelHeight + MANAGER_MARGIN_TOP + MANAGER_MARGIN_BOTTOM;
      const size = `${MANAGER_WINDOW_WIDTH}:${windowHeight}`;
      if (size === lastWindowSizeRef.current) return;
      lastWindowSizeRef.current = size;
      win
        .setSize(new LogicalSize(MANAGER_WINDOW_WIDTH, windowHeight))
        .catch((err) => console.error("调整便利贴管理窗尺寸失败:", err));
      // 便签数量变化会改窗口高度，贴屏幕下沿时要重新夹回工作区
      clampWindowToWorkArea(MANAGER_WINDOW_WIDTH, windowHeight);
    };

    resizeToContent();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(resizeToContent);
    observer.observe(panel);
    return () => observer.disconnect();
  }, [win, loading, notes.length]);

  // 记忆窗口位置：拖拽后自动保存，重开恢复
  useEffect(() => persistWindowPositionOnMove("sticky-notes-manager"), []);

  /**
   * 按住标题栏拖动本窗。
   *
   * 管理窗是 `decorations: false` 的无边框窗，没有原生标题栏；此处不挂拖拽面时，
   * 整窗**完全无法移动**（位置记忆也就永远只记得创建时的坐标）。用显式
   * startDragging()，与便签窗一致，而不是 data-tauri-drag-region 属性——后者的
   * 双击由 Tauri 转成 internal_toggle_maximize，会把这块定宽面板双击顶成整屏。
   * 标题栏里的「新建 / 唤出全部 / 收起全部 / 隐藏」是点击目标，命中按钮时不拖。
   * 失败要出声：静默吞掉异常时，「拖不动」在日志里查不到任何痕迹。
   */
  const startPanelDrag = (event: React.MouseEvent) => {
    if (event.button !== 0) return;
    if ((event.target as HTMLElement).closest("button")) return;
    event.preventDefault();
    win.startDragging().catch((err) => console.error("拖动便利贴管理窗失败:", err));
  };

  const refresh = useCallback(async () => {
    const seq = ++refreshSeqRef.current;
    // 记下发起刷新时的动作结算序号：若期间有动作完成并挂出提示，本次拿到的列表
    // 可能是动作前的快照，不能据此撤销 / 收窄那条提示。
    const actionSettleSeqAtStart = actionSettleSeqRef.current;
    try {
      // 启动提示与列表一起取：读取失败时 store 只返回空列表，不能让它显示成
      // 「还没有便利贴」——那会让用户以为数据被清空了。
      const [list, noticeResult] = await Promise.all([
        invoke<StickyNote[]>("get_sticky_notes"),
        invoke<StickyStorageNotice | null>("get_sticky_storage_notice")
          .then((notice) => ({ ok: true as const, notice }))
          .catch(() => ({ ok: false as const })),
      ]);
      // 有更新的刷新在跑：这次的结果已经过时，不能覆盖它。
      if (seq !== refreshSeqRef.current) return;
      setNotes(list);
      // 目标便签已不在列表（在便签窗被删等）：指向它的失败横幅和尝试序号都过期了。
      // 顺便回收历史便签的序号键，Map 不随长期使用无界增长。
      // key 形如 `command:noteId`，批量动作没有冒号；命令与 id 都不含冒号。
      const liveIds = new Set(list.map((note) => note.id));
      for (const key of actionLatestRef.current.keys()) {
        const sep = key.lastIndexOf(":");
        if (sep !== -1 && !liveIds.has(key.slice(sep + 1))) actionLatestRef.current.delete(key);
      }
      setActionError((current) => {
        if (!current) return null;
        // 本次刷新在动作完成之前就发出了：列表可能是动作前的快照，不能据此撤销 /
        // 收窄刚挂出的提示（挂载时恢复与首次刷新并行最容易撞上）。
        if (current.settledSeq !== undefined && current.settledSeq > actionSettleSeqAtStart) {
          return current;
        }
        // failedKey 存在 = 当前显示的是「覆盖在批量警告之上的单张错误」；
        // 没有 failedKey 且有 failedIds = 当前显示的就是批量警告本身
        const isOverlay = current.failedKey !== undefined;
        const isBatchDisplay = !isOverlay && current.failedIds !== undefined;

        // 当前显示的单张错误是否已被目标状态解决（与继承的批量清单无关）。
        // 注意：不按「收起失败且列表已是 visible=false」自动清除 —— 后端销毁/隐藏窗口与
        // 回滚 visible=true 同时失败时，数据虽为 false、窗口仍在桌面，自动清掉会把唯一
        // 的失败提示也藏起来；该提示保留到用户重试成功 / 关闭 / 删除 / 批量收起。
        let dropCurrent = false;
        if (current.target) {
          const targetNote = list.find((item) => item.id === current.target);
          // 目标便签已不存在（在便签窗被删等）：指向它的失败横幅已过期
          if (!targetNote) dropCurrent = true;
        }

        // 批量部分失败：按最新列表重新判定哪些失败项还没解决。
        // 后端建窗失败会回滚 visible=false，所以「仍为已收起」等于「还没贴回」；
        // 回滚也失败（仍在 rollbackFailedIds 里）的便签数据上是 visible=true，必须继续算失败。
        const hasTracking = current.failedIds !== undefined;
        const pending = hasTracking
          ? current.failedIds!.filter((id) => {
              const note = list.find((item) => item.id === id);
              if (!note) return false; // 已删除，不再等着被贴回
              if (current.rollbackFailedIds?.includes(id)) {
                // 回滚失败：数据 visible=true 时无法从列表判断有没有窗口，保守算未解决；
                // 一旦被收起（visible=false，例如收起全部），「未能打开」的警告不再成立
                return note.visible;
              }
              return !note.visible;
            })
          : [];
        const trackingEmpty = hasTracking && pending.length === 0;
        const trackingShrunk =
          hasTracking && !trackingEmpty && pending.length !== current.failedIds!.length;
        const trimmedRollback = current.rollbackFailedIds?.filter((id) => pending.includes(id));

        if (isBatchDisplay) {
          if (trackingEmpty) return null;
          if (!trackingShrunk) return current;
          // 有失败项被重试成功或删除：数量文案要跟着变，不能还说「有 N 张」
          return {
            ...current,
            failedIds: pending,
            rollbackFailedIds: trimmedRollback,
            message: current.renderFailed ? current.renderFailed(pending.length) : current.message,
          };
        }
        // 单张错误（纯单张，或覆盖在批量警告之上）
        if (dropCurrent) {
          if (isOverlay && hasTracking && !trackingEmpty) {
            // 单张错误已解决：恢复被它盖住的批量警告继续跟踪剩余失败项
            return {
              ...current,
              key: current.failedKey!,
              target: undefined,
              failedKey: undefined,
              disabled: undefined,
              failedIds: pending,
              rollbackFailedIds: trimmedRollback,
              message: current.renderFailed
                ? current.renderFailed(pending.length)
                : current.message,
            };
          }
          return null;
        }
        // 单张错误仍有效：只同步继承的批量跟踪，绝不据它清除或改写当前横幅的文案
        if (!hasTracking) return current;
        if (trackingEmpty) {
          return {
            ...current,
            failedIds: undefined,
            rollbackFailedIds: undefined,
            renderFailed: undefined,
            failedKey: undefined,
          };
        }
        if (trackingShrunk) {
          return { ...current, failedIds: pending, rollbackFailedIds: trimmedRollback };
        }
        return current;
      });
      // ★ 提示查询失败时**保留上一轮状态**：瞬时失败不能把已知的只读原因抹掉，
      //   否则界面会从「读取失败」退回「还没有便利贴」，正好骗了用户。
      if (noticeResult.ok) {
        const notice = noticeResult.notice;
        // 只有只读才是「读取失败」；损坏已备份这类提示走普通信息条，不能挡住空状态。
        setLoadError(notice?.readonly ? notice.message : null);
        setStorageNotice(!notice?.readonly && notice?.message ? notice.message : null);
      }
    } catch (err) {
      // 失败不能只留一行控制台日志：列表保持上一轮内容（可能为空），由 loadError
      // 决定界面说"读取失败"还是"还没有便利贴"。
      console.error("读取便利贴列表失败:", err);
      if (seq === refreshSeqRef.current) setLoadError(String(err));
    } finally {
      if (seq === refreshSeqRef.current) setLoading(false);
    }
  }, []);

  /** 读取失败后的重试：先回到加载态，避免连点期间停在旧报错上没有任何反馈 */
  const retryLoad = useCallback(() => {
    setLoading(true);
    void refresh();
  }, [refresh]);

  /** 横幅里点名是哪一张便签：取首行并截断，空便签沿用列表里的占位说法 */
  const noteCaption = (id: string): string => {
    const note = notes.find((item) => item.id === id);
    if (!note) return "";
    const firstLine = stripImgTokens(note.content.trim()).split("\n")[0] ?? "";
    if (!firstLine) return "空白便签";
    return truncateCaption(firstLine, 12);
  };

  /**
   * 执行一个会改存储 / 窗口的动作，并把失败摆到界面上。
   *
   * 只写 console.error 是不够的：后端返回的是「文件只读」「磁盘已满」这类可行动
   * 原因，用户看不到就只能反复点。报错按「命令 + 目标」归属，重试同一个动作成功
   * 才清掉；同一动作的并发尝试只认最后一次，过期结果一律丢弃 —— 否则连点两次时，
   * 先发的那次失败晚到，会把刚清掉的横幅重新挂出来。
   */
  const runAction = useCallback(
    ({ label, command, args, target, caption, checkResult, clearedNoteIds }: ActionRunOptions) => {
      // 身份带上目标 id：收起 A 失败后，收起 B 成功不能替 A 说「已经好了」
      const key = target ? `${command}:${target}` : command;
      const latest = (actionLatestRef.current.get(key) ?? 0) + 1;
      actionLatestRef.current.set(key, latest);
      // 无参命令保持单参调用：多传一个 undefined 会让调用形状与后端无关地变样
      const request = args === undefined ? invoke(command) : invoke(command, args);
      request.then(
        (result) => {
          // 已有更晚的同动作尝试：结果以它为准，这次成功不替它做决定
          if (actionLatestRef.current.get(key) !== latest) return;
          // 后端「成功但只做了一部分」：仍要告诉用户，不能因为 resolve 了就当作全好
          const warning = checkResult?.(result) ?? null;
          const clearedSet = new Set(clearedNoteIds?.(result) ?? []);
          if (!warning) {
            // 成功也可能修改 / 清除横幅（划掉失败项、批量成功清掉同类单目标失败）：
            // 推进结算序号并写进更新后的横幅，避免动作前发出的旧刷新把这些改动改回去。
            const settledSeq = ++actionSettleSeqRef.current;
            setActionError((current) => {
              if (!current) return null;
              const isOverlay = current.failedKey !== undefined;
              const isBatchDisplay = !isOverlay && current.failedIds !== undefined;

              // 整批收起成功：指向单张收起 / 唤出的失败提示以及批量唤出 / 恢复的部分失败
              // 警告都随这次收起一并失效（用户已选择全部收起，不再需要唤出）
              if (command === "collect_all_notes") {
                // 单张唤出失败会把便签回滚为可见 false，收起全部成功后该失败提示已失效；
                // 单张收起的失败提示则仅在目标当前可见（幽灵窗口）时保留。
                if (current.key.startsWith("show_sticky_note:")) {
                  return null;
                }
                if (current.key.startsWith("collect_sticky_note:")) {
                  const targetNote = current.target
                    ? notesRef.current.find((item) => item.id === current.target)
                    : undefined;
                  if (targetNote?.visible) return null;
                }
                if (
                  !isOverlay &&
                  (current.key === "show_all_notes" || current.key === "restore_pinned_notes")
                ) {
                  return null;
                }
                // 覆盖在批量提取警告上的其他单张错误（如删除失败）：只清掉继承的批量
                // 跟踪，保留当前单张错误显示
                if (
                  isOverlay &&
                  (current.failedKey === "show_all_notes" ||
                    current.failedKey === "restore_pinned_notes")
                ) {
                  // 当前单张错误本身就是这次收起失败，或是同批次的唤出/恢复失败：
                  // 整批收起成功已把它一并解决，必须清掉，不能留下过期失败文案
                  if (
                    current.key === key ||
                    current.key === current.failedKey ||
                    current.key === "show_all_notes" ||
                    current.key === "restore_pinned_notes"
                  ) {
                    return null;
                  }
                  return {
                    ...current,
                    failedIds: undefined,
                    rollbackFailedIds: undefined,
                    renderFailed: undefined,
                    failedKey: undefined,
                    settledSeq,
                  };
                }
              }

              // 当前显示的提示是否已被这次成功解决
              const dropCurrent =
                current.key === key ||
                (target !== undefined && current.key === `show_sticky_note:${target}`) ||
                (current.target !== undefined &&
                  clearedSet.has(current.target) &&
                  current.key.startsWith("show_sticky_note:"));

              // 批量跟踪清单：划掉本次成功的 target 与批量结果确认显示的 id
              const hasTracking = current.failedIds !== undefined;
              const pending = hasTracking
                ? current.failedIds!.filter(
                    (id) => !clearedSet.has(id) && !(target !== undefined && id === target),
                  )
                : [];
              const trackingEmpty = hasTracking && pending.length === 0;
              const trackingShrunk =
                hasTracking && !trackingEmpty && pending.length !== current.failedIds!.length;
              const trimmedRollback = current.rollbackFailedIds?.filter((id) =>
                pending.includes(id),
              );

              if (isBatchDisplay) {
                if (trackingEmpty) return null;
                if (dropCurrent || trackingShrunk) {
                  return {
                    ...current,
                    failedIds: pending,
                    rollbackFailedIds: trimmedRollback,
                    message: current.renderFailed
                      ? current.renderFailed(pending.length)
                      : current.message,
                    settledSeq,
                  };
                }
                return current;
              }
              // 单张错误（纯单张，或覆盖在批量警告之上）
              if (dropCurrent) {
                if (isOverlay && hasTracking && !trackingEmpty) {
                  // 单张错误已解决：恢复被它盖住的批量警告继续跟踪剩余失败项
                  return {
                    ...current,
                    key: current.failedKey!,
                    target: undefined,
                    failedKey: undefined,
                    disabled: undefined,
                    failedIds: pending,
                    rollbackFailedIds: trimmedRollback,
                    message: current.renderFailed
                      ? current.renderFailed(pending.length)
                      : current.message,
                    settledSeq,
                  };
                }
                return null;
              }
              // 单张错误仍有效：只同步继承的批量跟踪，不据它清除或改写当前横幅
              if (!hasTracking) return current;
              if (trackingEmpty) {
                return {
                  ...current,
                  failedIds: undefined,
                  rollbackFailedIds: undefined,
                  renderFailed: undefined,
                  failedKey: undefined,
                  settledSeq,
                };
              }
              if (trackingShrunk) {
                return {
                  ...current,
                  failedIds: pending,
                  rollbackFailedIds: trimmedRollback,
                  settledSeq,
                };
              }
              return current;
            });
            // 事件监听注册失败时事件收不到：成功分支也需主动刷新列表兜底
            if (listenerUnavailableRef.current) void refresh();
            return;
          }
          const serial = ++actionErrorSerialRef.current;
          const settledSeq = ++actionSettleSeqRef.current;
          // 横幅是单槽位：部分失败是刚刚这次操作的结果，显示最新结果（旧提示仍有日志）。
          // 但旧批量警告里「回滚失败」的幽灵便签（数据 visible=true、会被本次批量跳过）
          // 不能被新结果丢掉，合并进新警告继续提示。
          setActionError((current) => {
            const carried =
              current?.rollbackFailedIds?.filter(
                (id) =>
                  current.failedIds?.includes(id) &&
                  !clearedSet.has(id) &&
                  !(warning.failedIds ?? []).includes(id),
              ) ?? [];
            if (carried.length === 0) {
              return {
                key,
                target,
                message: warning.message,
                failedIds: warning.failedIds,
                rollbackFailedIds: warning.rollbackFailedIds,
                renderFailed: warning.renderFailed,
                settledSeq,
                serial,
              };
            }
            const failedIds = [...(warning.failedIds ?? []), ...carried];
            return {
              key,
              target,
              message: warning.renderFailed
                ? warning.renderFailed(failedIds.length)
                : warning.message,
              failedIds,
              rollbackFailedIds: [...(warning.rollbackFailedIds ?? []), ...carried],
              renderFailed: warning.renderFailed,
              settledSeq,
              serial,
            };
          });
          // 后端即使发了事件也可能因监听注册失败没收到：主动刷新一次列表，让回滚后的
          // 状态与横幅一致
          void refresh();
        },
        (err) => {
          // 日志也带上目标：多张便签的同名动作失败时，光看命令分不清是哪一张
          const targetHint = caption ? `（${caption}）` : "";
          console.error(`${label}失败${targetHint}:`, err);
          // 先推进动作结算序号再刷新：这次失败触发的刷新应该能按最新列表判断
          // （目标已不存在时清掉刚挂出的错误），不能被自己的旧序号挡住。
          const settledSeq = ++actionSettleSeqRef.current;
          // 失败不代表后端什么都没做：新建是「先落盘、再建窗」，建窗失败时便签已经
          // 存在。过期失败同样可能已落盘，也要刷新，否则新便签会一直隐身到下一次刷新。
          void refresh();
          // 已被更晚的同动作尝试取代：横幅以更晚那次为准，这条只进日志
          if (actionLatestRef.current.get(key) !== latest) return;
          const serial = ++actionErrorSerialRef.current;
          const disabled = String(err).includes("便利贴工具已禁用");
          // 单槽位：显示最新失败的文案，但保留之前批量警告里尚未解决的失败清单与
          // 文案生成器（含重试同一批量动作再次报错：回滚失败的幽灵便签仍要继续跟踪）。
          // failedKey 记下被盖住的批量警告 key；同 key 时由关闭 / 成功逻辑区分处理。
          setActionError((current) => ({
            key,
            target,
            message: `${label}失败${targetHint}：${errorDetail(err)}`,
            failedIds: current?.failedIds,
            rollbackFailedIds: current?.rollbackFailedIds,
            renderFailed: current?.renderFailed,
            failedKey: current?.failedKey ?? (current?.failedIds ? current.key : undefined),
            settledSeq,
            serial,
            disabled,
          }));
        },
      );
    },
    [refresh],
  );

  // 最新列表镜像给事件回调 / 状态清理函数读取（避免闭包拿到旧列表）
  const notesRef = useRef(notes);
  notesRef.current = notes;
  // 列表是否仍在加载：加载中 notes 为空不代表便签都被删了，清理提示时不能据此丢弃失败项
  const loadingRef = useRef(loading);
  loadingRef.current = loading;

  /**
   * 关闭横幅 / 清除某条已失效提示：若当前只是「单张错误盖在批量警告之上」，去掉的
   * 只是这张单张错误，仍需处理的批量失败项要恢复成批量警告继续跟踪，不能一起丢掉。
   * 恢复出的横幅写进新的结算序号，避免关闭前发出的旧刷新用旧快照改回去。
   */
  const dropOverlayOrClear = useCallback(
    (current: ActionFailure | null, settledSeqOverride?: number): ActionFailure | null => {
      if (!current) return null;
      if (current.failedKey && current.failedIds?.length) {
        // 同动作命令失败（failedKey === key）：用户关闭即整体清空，不恢复旧批量警告
        if (current.failedKey === current.key) return null;
        const list = notesRef.current;
        const pending = loadingRef.current
          ? current.failedIds
          : current.failedIds.filter((id) => {
              const note = list.find((item) => item.id === id);
              if (!note) return false;
              if (current.rollbackFailedIds?.includes(id)) return note.visible;
              return !note.visible;
            });
        if (pending.length === 0) return null;
        return {
          key: current.failedKey,
          target: undefined,
          disabled: undefined,
          failedIds: pending,
          rollbackFailedIds: current.rollbackFailedIds?.filter((id) => pending.includes(id)),
          renderFailed: current.renderFailed,
          message: current.renderFailed ? current.renderFailed(pending.length) : current.message,
          serial: current.serial,
          settledSeq: settledSeqOverride ?? ++actionSettleSeqRef.current,
        };
      }
      return null;
    },
    [],
  );

  // 挂载：恢复所有"已钉在桌面"的便签窗口（若工具曾被禁用销毁过），并刷新列表
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const start = async () => {
      // 先挂事件监听再发起恢复 / 首次读取：恢复失败的回滚会广播 sticky-notes-changed，
      // 监听晚一步注册就会丢掉这次刷新，列表停在回滚前的「已贴在桌面」。
      try {
        const un = await listen("sticky-notes-changed", () => {
          if (!disposed) void refresh();
        });
        if (disposed) {
          un();
          return;
        }
        unlisten = un;
      } catch (err) {
        listenerUnavailableRef.current = true;
        console.error("监听便利贴变化失败:", err);
      }
      if (disposed) return;
      // 以前是 `.catch(() => {})`：已钉便签重建失败时用户零感知。走 runAction 至少
      // 进日志并挂横幅。单张建窗失败由后端随返回值带回失败 id（部分恢复也要说），
      // 并传 rollbackOnFailure：管理窗能展示失败，回滚后才能从列表直接重试。
      runAction({
        label: "恢复已钉便利贴",
        command: "restore_pinned_notes",
        args: { rollbackOnFailure: true },
        clearedNoteIds: (result) => bulkResultFrom(result)?.shownIds ?? [],
        checkResult: (result) => {
          const parsed = bulkResultFrom(result);
          if (!parsed || parsed.failed.length === 0) return null;
          return {
            message: `恢复已钉便利贴：有 ${parsed.failed.length} 张未能打开，可在列表中点击对应便利贴重试`,
            failedIds: parsed.failed,
            rollbackFailedIds: parsed.rollbackFailed,
            renderFailed: (count) =>
              `恢复已钉便利贴：有 ${count} 张未能打开，可在列表中点击对应便利贴重试`,
          };
        },
      });
      void refresh();
    };
    void start();
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [refresh, runAction]);

  // 管理窗被重新显示（隐藏后再唤出 / 工具禁用后重新启用）：窗口只 hide 不销毁，前端
  // 状态会跨隐藏保留 —— 清掉可能已不成立的旧提示并刷新列表。
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listen("sticky-manager-shown", () => {
      if (disposed) return;
      // 清掉「工具已禁用」这类随重新启用已不成立的旧状态（若是盖在批量警告上的
      // 覆盖层，恢复批量跟踪而不是整条丢掉）；随后再刷新按最新列表对账。
      // 结算序号在调用 refresh 之前同步推进，避免状态更新延迟执行导致刷新被守卫跳过。
      const settledSeq = ++actionSettleSeqRef.current;
      setActionError((current) =>
        current?.disabled ? dropOverlayOrClear(current, settledSeq) : current,
      );
      void refresh();
    })
      .then((un) => {
        if (disposed) un();
        else unlisten = un;
      })
      .catch(() => {
        listenerUnavailableRef.current = true;
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [refresh, dropOverlayOrClear]);

  const createNote = () => {
    cancelConfirmDelete();
    runAction({ label: "新建便利贴", command: "create_sticky_note", args: { colorId: "yellow" } });
  };

  const showNote = (id: string) => {
    cancelConfirmDelete();
    runAction({
      label: "唤出便利贴",
      command: "show_sticky_note",
      args: { id },
      target: id,
      caption: noteCaption(id),
    });
  };

  const collectNote = (id: string) => {
    cancelConfirmDelete();
    runAction({
      label: "收起便利贴",
      command: "collect_sticky_note",
      args: { id },
      target: id,
      caption: noteCaption(id),
    });
  };

  // 删除需二次确认（与单张便签一致）：首次点击进入待确认态并 3 秒超时复位，
  // 超时前再次点击同一行才真正删除。
  const deleteNote = (id: string) => {
    if (confirmDeleteId === id) {
      cancelConfirmDelete();
      runAction({
        label: "删除便利贴",
        command: "delete_sticky_note",
        args: { id },
        target: id,
        caption: noteCaption(id),
      });
      return;
    }
    cancelConfirmDelete();
    setConfirmDeleteId(id);
    confirmTimerRef.current = window.setTimeout(() => setConfirmDeleteId(null), 3000);
  };

  const pinnedCount = notes.filter((note) => note.visible).length;
  const hiddenCount = notes.length - pinnedCount;

  /**
   * 关闭横幅：若当前只是「单张错误盖在批量警告之上」，关掉的只是这张单张错误，
   * 仍需处理的批量失败项要恢复成批量警告继续跟踪，不能一起丢掉。
   */
  const dismissActionError = () => setActionError(dropOverlayOrClear);

  return (
    <div className="snm-window">
      <section className="snm-panel" ref={panelRef} aria-label="便利贴管理">
        <header className="snm-header" onMouseDown={startPanelDrag}>
          <div className="snm-title">
            <ToolIcon name="StickyNote" size={15} />
            <span>便利贴</span>
            {notes.length > 0 && <span className="snm-count">{notes.length}</span>}
          </div>
          <div className="snm-header-actions">
            <button
              type="button"
              className="snm-icon-btn is-brand"
              title="新建便利贴"
              aria-label="新建便利贴"
              onClick={createNote}
            >
              <Icon name="Plus" size={16} />
            </button>
            {/* 与「收起全部」成对：放出（Maximize2，箭头朝外）在前、收起（Minimize2，箭头
                朝内）在后，两个图标互为反向，读起来就是一组「批量放出 / 批量收回」。
                各自按「有没有对应目标的便签」置灰 —— 没有已收起的便签时放出是空操作。 */}
            <button
              type="button"
              className="snm-icon-btn"
              title="把所有已收起的便利贴贴回桌面"
              aria-label="唤出全部便利贴"
              disabled={hiddenCount === 0}
              onClick={() => {
                cancelConfirmDelete();
                // 后端对单张建窗失败不抛错，而是把失败 id 放进返回值（并回滚
                // visible=false）；拿到非空失败列表就提示，不能把部分成功当全好。
                runAction({
                  label: "唤出全部便利贴",
                  command: "show_all_notes",
                  clearedNoteIds: (result) => bulkResultFrom(result)?.shownIds ?? [],
                  checkResult: (result) => {
                    const parsed = bulkResultFrom(result);
                    if (!parsed || parsed.failed.length === 0) return null;
                    return {
                      message: `唤出全部便利贴：有 ${parsed.failed.length} 张未能贴回桌面，可在列表中点击对应便利贴重试`,
                      failedIds: parsed.failed,
                      rollbackFailedIds: parsed.rollbackFailed,
                      renderFailed: (count) =>
                        `唤出全部便利贴：有 ${count} 张未能贴回桌面，可在列表中点击对应便利贴重试`,
                    };
                  },
                });
              }}
            >
              <Icon name="Maximize2" size={15} />
            </button>
            <button
              type="button"
              className="snm-icon-btn"
              title="收起全部已钉在桌面的便利贴"
              aria-label="收起全部便利贴"
              disabled={pinnedCount === 0}
              onClick={() => {
                cancelConfirmDelete();
                runAction({ label: "收起全部便利贴", command: "collect_all_notes" });
              }}
            >
              <Icon name="Minimize2" size={15} />
            </button>
            <button
              type="button"
              className="snm-icon-btn"
              title="隐藏本窗口（便签仍保留）"
              aria-label="隐藏管理窗"
              onClick={() => {
                cancelConfirmDelete();
                runAction({ label: "隐藏管理窗", command: "hide_sticky_notes_manager" });
              }}
            >
              <Icon name="X" size={15} />
            </button>
          </div>
        </header>

        {/* 刷新失败但手里还留着上一轮列表时，不清空、也不装作没事：继续显示旧数据，
            同时说清「这可能是过时的」—— 张数不一定准，用户不该被一个安静的数字骗到。
            放在摘要行**之前**：要过时的正是下面那些数字和条目，提示必须在它们上面。 */}
        {!loading && loadError && notes.length > 0 && (
          <div className="snm-error-note" role="alert">
            列表刷新失败，下面显示的内容可能已经过时：{loadError}
          </div>
        )}

        {/* 动作失败（新建 / 唤出 / 收起 / 删除 / 批量）：必须真的说出来 ——
            只进控制台的话，用户会以为操作生效。重试同一动作成功后自动消失；
            也可手动关闭：问题可能在别处已经处理掉，不能让横幅常驻。
            **不套 `!loading`**：加载期间标题栏按钮照样能点，失败提示不该被列表加载挡掉。
            `role="alert"` 只放在文字上：关闭按钮不该被算进告警正文；`key=serial` 也
            只换文字节点，同一动作重复失败时重新播报，却不卸载按钮、不丢键盘焦点。 */}
        {actionError && (
          <div className="snm-error-note snm-action-error" title={actionError.message}>
            <span key={actionError.serial} className="snm-action-error-text" role="alert">
              {actionError.message}
            </span>
            <button
              type="button"
              className="snm-action-error-dismiss"
              title="关闭错误提示"
              aria-label="关闭错误提示"
              onClick={dismissActionError}
            >
              <Icon name="X" size={12} />
            </button>
          </div>
        )}

        {/* 非致命提示（内容损坏已备份等）：store 仍可写入，这里只告知、不挡空状态；
            也不套错误样式 —— 用户不需要为一个已经处理好的问题“重试”。 */}
        {!loading && storageNotice && (
          <div className="snm-notice-note" role="status" title={storageNotice}>
            {storageNotice}
          </div>
        )}

        {/* 摘要行只在有便签时出现："桌面 0 张" 是纯噪声，还会把空状态顶下去 */}
        {notes.length > 0 && (
          <div className="snm-summary">
            {/* 分隔符只跟随第二段：写成 `pinnedCount > 0 && hiddenCount > 0` 时，
                全部收起（pinnedCount=0）会拼成「桌面 0 张已收起 3 张」的连读。 */}
            桌面 {pinnedCount} 张{hiddenCount > 0 ? " · " : ""}
            {hiddenCount > 0 ? `已收起 ${hiddenCount} 张` : ""}
          </div>
        )}

        {loading ? (
          <div className="snm-empty">加载中…</div>
        ) : loadError && notes.length === 0 ? (
          /* ★ 读不出来就说读不出来。这里**必须**先于空状态判定：一旦落到下一分支，
             界面会显示「还没有便利贴 / 新建第一张」，用户读了会以为便签被清空了。
             「内容暂未加载」这半句与单张便签窗的失败卡片（StickyNote.tsx）同一措辞 ——
             同一个功能、同一种失败，两处说法不该各写一套。 */
          <div className="snm-empty is-error" role="alert">
            <ToolIcon name="StickyNote" size={24} />
            <p>读取便利贴列表失败，内容暂未加载</p>
            <p className="snm-error-detail" title={loadError}>
              {loadError}
            </p>
            <button type="button" className="snm-add-btn" onClick={retryLoad}>
              重试
            </button>
          </div>
        ) : notes.length === 0 ? (
          <div className="snm-empty">
            <ToolIcon name="StickyNote" size={24} />
            <p>还没有便利贴</p>
            <button type="button" className="snm-add-btn" onClick={createNote}>
              <Icon name="Plus" size={14} />
              新建第一张
            </button>
          </div>
        ) : (
          <ul className="snm-list">
            {notes.map((note) => {
              const color = getNoteColor(note.colorId);
              const firstLine = stripImgTokens(note.content.trim()).split("\n")[0] || "";
              const preview = firstLine || "空白便利贴";
              const empty = stripImgTokens(note.content.trim()).length === 0;
              return (
                <li
                  key={note.id}
                  className={`snm-item ${note.visible ? "" : "is-hidden"} ${confirmDeleteId === note.id ? "is-confirming" : ""}`}
                >
                  <button
                    type="button"
                    className="snm-item-main"
                    title={note.visible ? "点击到桌面聚焦该便签" : "点击在桌面重新打开"}
                    onClick={() => showNote(note.id)}
                  >
                    <span
                      className="snm-dot"
                      style={{ backgroundColor: color.swatch }}
                      aria-hidden="true"
                    />
                    <span className="snm-item-text">
                      <span className={`snm-preview ${empty ? "is-placeholder" : ""}`}>
                        {empty ? "空白便签" : preview}
                      </span>
                      <span
                        className={`snm-meta ${confirmDeleteId === note.id ? "is-danger-text" : ""}`}
                      >
                        {confirmDeleteId === note.id
                          ? "再点一次确认删除"
                          : `${note.visible ? "已贴在桌面" : "已收起"}${note.updatedAt ? ` · ${formatTime(note.updatedAt)}` : ""}`}
                      </span>
                    </span>
                  </button>
                  <span className="snm-item-actions">
                    {note.visible ? (
                      <button
                        type="button"
                        className="snm-icon-btn"
                        title="收起（数据保留）"
                        aria-label="收起该便签"
                        onClick={() => collectNote(note.id)}
                      >
                        <Icon name="EyeOff" size={14} />
                      </button>
                    ) : (
                      <button
                        type="button"
                        className="snm-icon-btn"
                        title="重新贴到桌面"
                        aria-label="唤出该便签"
                        onClick={() => showNote(note.id)}
                      >
                        <Icon name="Eye" size={14} />
                      </button>
                    )}
                    <button
                      type="button"
                      className={`snm-icon-btn is-danger ${confirmDeleteId === note.id ? "is-confirm" : ""}`}
                      title={confirmDeleteId === note.id ? "再点一次确认删除" : "彻底删除"}
                      aria-label={confirmDeleteId === note.id ? "确认删除该便签" : "删除该便签"}
                      onClick={() => deleteNote(note.id)}
                    >
                      <Icon name="Trash2" size={14} />
                    </button>
                  </span>
                </li>
              );
            })}
          </ul>
        )}
      </section>
    </div>
  );
}

export default StickyNoteManager;
