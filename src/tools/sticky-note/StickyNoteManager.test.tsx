import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { readFileSync } from "node:fs";
import { fileURLToPath, URL as NodeURL } from "node:url";
import { invoke } from "@tauri-apps/api/core";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  clearMockListeners,
  emitMockEvent,
  mockStartDragging,
  setMockWindow,
} from "../../test/tauri-mock";
import StickyNoteManager from "./StickyNoteManager";

const mockInvoke = vi.mocked(invoke);

/**
 * 声明级真值：测试环境（happy-dom）不做布局，量不到面板实际高度、也判断不出按钮是不是
 * 整宽，只能对着 CSS 源码断言（同 UtilityHub.test.tsx / tooltipDirection.test.ts 的思路）。
 * 用 node:url 的 URL 解析：测试环境里全局 URL 被换掉，fileURLToPath 会认不出来。
 */
function readManagerCss(): string {
  const css = readFileSync(
    fileURLToPath(new NodeURL("./StickyNoteManager.css", import.meta.url)),
    "utf8",
  );
  return css.replace(/\/\*[\s\S]*?\*\//g, "").replace(/\s+/g, " ");
}

function ruleFor(css: string, selector: string): string {
  const start = css.indexOf(`${selector} {`);
  return start === -1 ? "" : css.slice(start, css.indexOf("}", start));
}

const NOTES = [
  {
    id: "note-1",
    content: "买牛奶\n和面包",
    colorId: "yellow",
    visible: true,
    createdAt: "2026-09-07T00:00:00Z",
    updatedAt: "2026-09-07T01:00:00Z",
  },
  {
    id: "note-2",
    content: "",
    colorId: "pink",
    visible: false,
    createdAt: "2026-09-07T02:00:00Z",
    updatedAt: "2026-09-07T02:00:00Z",
  },
];

function mockDefault() {
  mockInvoke.mockImplementation((command: string) => {
    if (command === "get_sticky_notes") return Promise.resolve(NOTES);
    if (command === "restore_pinned_notes") return Promise.resolve(1);
    return Promise.resolve();
  });
}

describe("StickyNoteManager", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    setMockWindow({ label: "sticky-notes-manager" });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("挂载时恢复已钉便签并渲染列表（含已收起占位）", async () => {
    mockDefault();
    render(<StickyNoteManager />);

    expect(await screen.findByText("买牛奶")).toBeTruthy();
    expect(screen.getByText("空白便签")).toBeTruthy();
    // 摘要：桌面 1 张 · 已收起 1 张
    expect(screen.getByText(/桌面 1 张/)).toBeTruthy();
    expect(screen.getByText(/已收起 1 张/)).toBeTruthy();
    // 恢复已钉便签被调用（管理窗能展示失败，要求后端回滚建窗失败的 visible）
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("restore_pinned_notes", {
        rollbackOnFailure: true,
      });
    });
  });

  it("无便签时展示空状态并可新建", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve([]);
      if (command === "restore_pinned_notes") return Promise.resolve(0);
      return Promise.resolve();
    });
    render(<StickyNoteManager />);

    expect(await screen.findByText("还没有便利贴")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "新建第一张" }));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("create_sticky_note", { colorId: "yellow" });
    });
  });

  // 读不到列表 ≠ 没有便签。走空状态分支会说成「还没有便利贴 / 新建第一张」，
  // 用户读了会以为便签被清空了（磁盘上其实还在），必须显示成读取失败。
  it("列表读取失败时显示读取失败与重试，而不是空状态", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.reject(new Error("数据库被占用"));
      return Promise.resolve();
    });
    // 这条失败是故意的：拦下 console.error，别把栈刷进测试输出（同 TextToolbar.test.tsx）
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);

    expect(await screen.findByText("读取便利贴列表失败，内容暂未加载")).toBeTruthy();
    expect(screen.getByText(/数据库被占用/)).toBeTruthy();
    // 状态是**说出来**的：屏幕阅读器也要能立刻播报（同单张便签窗的失败卡片）
    expect(screen.getByRole("alert")).toBeTruthy();
    // ★ 断言「不显示空状态」这条本身：只说「显示了失败」时，两个分支同时渲染也照样绿
    expect(screen.queryByText("还没有便利贴")).toBeNull();
    expect(screen.queryByRole("button", { name: "新建第一张" })).toBeNull();
    // 没有任何数据时也不能挂「以下内容可能已过时」——那条提示是给上一轮列表用的，
    // 这里下面什么都没有，挂上去只会让人以为屏幕上还有一份没看到的旧列表
    expect(screen.queryByText(/可能已经过时/)).toBeNull();
    // 界面之外仍要留下日志：报错原文进了 UI，排查时也不能只剩一个空手
    expect(consoleSpy).toHaveBeenCalledWith("读取便利贴列表失败:", expect.anything());
    consoleSpy.mockRestore();
  });

  it("列表读为空但后端报告只读时，显示原因而不是「还没有便利贴」", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve([]);
      if (command === "get_sticky_storage_notice")
        return Promise.resolve({
          message: "便利贴文件读取失败（被占用），本次运行不会保存任何修改",
          readonly: true,
        });
      if (command === "restore_pinned_notes") return Promise.resolve(0);
      return Promise.resolve();
    });
    render(<StickyNoteManager />);

    expect(await screen.findByText("读取便利贴列表失败，内容暂未加载")).toBeTruthy();
    expect(screen.getByText(/便利贴文件读取失败/)).toBeTruthy();
    expect(screen.queryByText("还没有便利贴")).toBeNull();
  });

  // 内容损坏已备份时 store 仍可写入：这是信息提示，不是读取失败。
  // 当成失败会让空列表卡在错误态、重试永远无效，还藏起「新建第一张」。
  it("损坏已备份（可写）时只显示信息提示，不进入读取失败态", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve([]);
      if (command === "get_sticky_storage_notice")
        return Promise.resolve({
          message: "便利贴文件内容损坏，已备份为 notes.json.bak，本次从空列表开始",
          readonly: false,
        });
      if (command === "restore_pinned_notes") return Promise.resolve(0);
      return Promise.resolve();
    });
    render(<StickyNoteManager />);

    expect(await screen.findByText(/已备份为 notes\.json\.bak/)).toBeTruthy();
    expect(screen.queryByText("读取便利贴列表失败，内容暂未加载")).toBeNull();
    // 空状态照常可用：用户能直接新建，而不是被一个假错误挡住
    expect(screen.getByText("还没有便利贴")).toBeTruthy();
    expect(screen.getByRole("button", { name: "新建第一张" })).toBeTruthy();
  });

  // 提示查询瞬时失败 ≠ 问题消失：不能把已知的只读原因清掉，否则界面
  // 会从「读取失败」退回「还没有便利贴」，正好骗了用户。
  it("提示查询瞬时失败时保留已知的读取失败状态", async () => {
    let noticeCalls = 0;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve([]);
      if (command === "get_sticky_storage_notice") {
        noticeCalls += 1;
        return noticeCalls === 1
          ? Promise.resolve({
              message: "便利贴文件读取失败（被占用），本次运行不会保存任何修改",
              readonly: true,
            })
          : Promise.reject(new Error("IPC 超时"));
      }
      if (command === "restore_pinned_notes") return Promise.resolve(0);
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    expect(await screen.findByText("读取便利贴列表失败，内容暂未加载")).toBeTruthy();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "重试" }));
      await Promise.resolve();
    });
    expect(screen.getByText("读取便利贴列表失败，内容暂未加载")).toBeTruthy();
    expect(screen.queryByText("还没有便利贴")).toBeNull();
  });

  it("读取失败后点重试：先回到加载态，成功后恢复列表并清掉报错", async () => {
    let attempt = 0;
    // 重试的那次读取挂住不返回，好让「点下去有没有反馈」这一段能被断言到
    // （直接 resolve 的话，加载态可能在同一批微任务里就被列表替掉，断言会飘）。
    let resolveRetry: (notes: unknown) => void = () => {};
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") {
        attempt += 1;
        if (attempt === 1) return Promise.reject(new Error("数据库被占用"));
        return new Promise((resolve) => {
          resolveRetry = resolve;
        });
      }
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("读取便利贴列表失败，内容暂未加载");

    fireEvent.click(screen.getByRole("button", { name: "重试" }));

    // 点下去要立刻有反馈：回到加载态，而不是停在旧报错上一动不动
    expect(screen.getByText("加载中…")).toBeTruthy();
    expect(screen.queryByText("读取便利贴列表失败，内容暂未加载")).toBeNull();

    await act(async () => {
      resolveRetry(NOTES);
    });

    expect(await screen.findByText("买牛奶")).toBeTruthy();
    expect(screen.queryByText("读取便利贴列表失败，内容暂未加载")).toBeNull();
    // ★ 读成功必须把上一轮的报错一并清掉：只清「失败态」不清 loadError 的话，列表回来了
    // 却永远挂着「以下内容可能已经过时」—— 拿新鲜数据说它过时，同样是骗人。
    expect(screen.queryByText(/可能已经过时/)).toBeNull();
    consoleSpy.mockRestore();
  });

  // 手里还有上一轮数据时刷新失败：继续显示旧列表，但要说明它可能过时 ——
  // 静默保留会让人把旧张数当成本轮的事实。
  it("刷新失败但已有列表时保留旧数据并提示可能过时", async () => {
    let failing = false;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") {
        return failing ? Promise.reject(new Error("数据库被占用")) : Promise.resolve(NOTES);
      }
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    failing = true;
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    await act(async () => {
      emitMockEvent("sticky-notes-changed", null);
    });

    // 旧便签仍在，同时挂出「可能已经过时」的提示
    expect(screen.getByText("买牛奶")).toBeTruthy();
    expect(screen.getByText(/可能已经过时/)).toBeTruthy();
    // 仍有数据时不该退化成整屏失败态
    expect(screen.queryByText("读取便利贴列表失败，内容暂未加载")).toBeNull();
    consoleSpy.mockRestore();
  });

  // 连续变化时 `sticky-notes-changed` 会触发多次刷新；早发出的请求晚回来
  // 不能把新列表覆盖成旧值。
  it("刷新响应乱序时只认最后一次", async () => {
    const pending: Array<(notes: unknown) => void> = [];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes")
        return new Promise((resolve) => {
          pending.push(resolve as (notes: unknown) => void);
        });
      if (command === "restore_pinned_notes") return Promise.resolve(0);
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    await act(async () => {
      emitMockEvent("sticky-notes-changed", null);
      await Promise.resolve();
    });
    expect(pending.length).toBe(2);

    const newer = [{ ...NOTES[0], id: "new", content: "新的内容" }];
    const older = [{ ...NOTES[0], id: "old", content: "过期的内容" }];
    await act(async () => {
      pending[1](newer);
      await Promise.resolve();
    });
    expect(await screen.findByText("新的内容")).toBeTruthy();

    // 旧请求这时才返回：必须被丢弃
    await act(async () => {
      pending[0](older);
      await Promise.resolve();
    });
    expect(screen.getByText("新的内容")).toBeTruthy();
    expect(screen.queryByText("过期的内容")).toBeNull();
  });

  it("标题栏新建按钮创建新便签", async () => {
    mockDefault();
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    fireEvent.click(screen.getByRole("button", { name: /新建便利贴/ }));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("create_sticky_note", { colorId: "yellow" });
    });
  });

  // 窗口不是固定尺寸：高度由面板实测高度 + 上下投影留白算出并下发给原生窗。
  // 少了这一步，空状态（内容只有一百多像素）也会被撑成一大片空白 —— 用户看到的
  // 就是「按钮孤零零悬在面板中央」。
  it("按面板实测高度下发窗口尺寸（含上下投影留白）", async () => {
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({
      width: 332,
      height: 157,
    } as DOMRect);
    mockDefault();

    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const window = (await import("@tauri-apps/api/webviewWindow")).getCurrentWebviewWindow();
    await waitFor(() => {
      // 面板 157 + 顶部留白 14 + 底部留白 28；宽度固定 360（面板 332 + 左右各 14）
      expect(window.setSize).toHaveBeenCalledWith(
        expect.objectContaining({ width: 360, height: 199 }),
      );
    });
    // 只下发一次：面板没变就不再 setSize（ResizeObserver 首次回调、notes 变化重跑都必须
    // 被尺寸去重吃掉），否则窗口会被反复重排。
    expect(window.setSize).toHaveBeenCalledTimes(1);
  });

  it("面板高度由内容决定（窗口自适应成立的前提）", () => {
    const css = readManagerCss();

    // 面板/外框一旦撑满窗口，实测高度就等于窗口高度，窗口只会越调越大（反馈环）
    expect(ruleFor(css, ".snm-window")).not.toMatch(/height: 100vh/);
    expect(ruleFor(css, ".snm-panel")).not.toMatch(/height: 100%/);
    // 空状态同理：撑满面板就把窗口拉回固定高度，又变成一大片空白
    expect(ruleFor(css, ".snm-empty")).not.toMatch(/flex: 1/);
    // 便签多时靠 max-height 收口，不能让列表无限撑高窗口
    expect(ruleFor(css, ".snm-list")).toMatch(/max-height: \d+px/);
    // 空状态的新建按钮是自撑宽的胶囊，不是整宽主按钮
    expect(ruleFor(css, ".snm-add-btn")).toMatch(/display: inline-flex/);
    expect(ruleFor(css, ".snm-add-btn")).not.toMatch(/width: 100%/);
  });

  // 「读不到」和「还没有便利贴」必须是两种长得不一样的东西：同形同色的话，这次修好的
  // 文案也会被一眼扫成空状态。声明级真值只能对着 CSS 源码断言（同本文件的高度守卫）。
  it("读取失败态在样式上与空状态分得开", () => {
    const css = readManagerCss();
    // 失败态整块走危险色（选择器是并列的，用正则匹配选择器列表）
    expect(css).toMatch(/\.snm-empty\.is-error[^{]*\{[^}]*--color-danger/);
    // 空状态自身**不能**是危险色：那是「还没有便利贴」，不是出错
    expect(ruleFor(css, ".snm-empty")).not.toMatch(/--color-danger/);
  });

  it("点击行唤出已收起的便签", async () => {
    mockDefault();
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    fireEvent.click(screen.getByRole("button", { name: "唤出该便签" }));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("show_sticky_note", { id: "note-2" });
    });
  });

  it("收起已钉在桌面的便签", async () => {
    mockDefault();
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    fireEvent.click(screen.getByRole("button", { name: "收起该便签" }));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("collect_sticky_note", { id: "note-1" });
    });
  });

  // 「全部唤出」是「全部收起」的逆操作：批量把已收起的便签贴回桌面。
  it("全部唤出按钮把所有已收起的便签贴回桌面", async () => {
    mockDefault();
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const showAllBtn = screen.getByLabelText("唤出全部便利贴");
    // 有 1 张已收起 → 可点
    expect(showAllBtn).not.toBeDisabled();
    fireEvent.click(showAllBtn);
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("show_all_notes");
    });
  });

  // 两个批量按钮各自按「有没有对应目标的便签」置灰：没有已收起的便签时「全部唤出」
  // 是空操作，没有已贴桌面的便签时「全部收起」是空操作。**两个方向都钉住**——只断言
  // 一边的话，把判定条件写反（例如两边都拿 pinnedCount）在另一边仍然是绿的。
  it("批量按钮按各自的目标数量置灰", async () => {
    const renderWith = async (notes: unknown[]) => {
      mockInvoke.mockImplementation((command: string) => {
        if (command === "get_sticky_notes") return Promise.resolve(notes);
        return Promise.resolve();
      });
      const view = render(<StickyNoteManager />);
      await waitFor(() => {
        expect(view.container.querySelectorAll(".snm-item").length).toBe(notes.length);
      });
      return view;
    };

    // 全部已贴在桌面：能收起、不能唤出
    const pinnedOnly = await renderWith([NOTES[0]]);
    expect(screen.getByLabelText("唤出全部便利贴")).toBeDisabled();
    expect(screen.getByLabelText("收起全部便利贴")).not.toBeDisabled();
    pinnedOnly.unmount();

    // 全部已收起：能唤出、不能收起
    const hiddenOnly = await renderWith([{ ...NOTES[1] }]);
    expect(screen.getByLabelText("唤出全部便利贴")).not.toBeDisabled();
    expect(screen.getByLabelText("收起全部便利贴")).toBeDisabled();
    hiddenOnly.unmount();
  });

  it("删除需二次确认：首击仅进入待确认态，二次点击才彻底删除", async () => {
    mockDefault();
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    // 删除"已收起"的那张（note-2，空白便签所在行）
    const hiddenRow = screen.getByText("空白便签").closest("li");
    expect(hiddenRow).not.toBeNull();

    // 第一次点击：进入待确认态，不触发删除
    fireEvent.click(within(hiddenRow as HTMLElement).getByRole("button", { name: "删除该便签" }));
    expect(mockInvoke).not.toHaveBeenCalledWith("delete_sticky_note", expect.anything());
    expect(within(hiddenRow as HTMLElement).getByText("再点一次确认删除")).toBeTruthy();

    // 超时前再次点击同一行：真正删除
    fireEvent.click(
      within(hiddenRow as HTMLElement).getByRole("button", { name: "确认删除该便签" }),
    );
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("delete_sticky_note", { id: "note-2" });
    });
  });

  it("待确认时点击其他行的删除会切换目标，不会立即删除", async () => {
    mockDefault();
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const row1 = screen.getByText("买牛奶").closest("li");
    const row2 = screen.getByText("空白便签").closest("li");
    expect(row1).not.toBeNull();
    expect(row2).not.toBeNull();

    // 先对 note-1 进入待确认态
    fireEvent.click(within(row1 as HTMLElement).getByRole("button", { name: "删除该便签" }));
    expect(within(row1 as HTMLElement).getByText("再点一次确认删除")).toBeTruthy();

    // 改对 note-2 进入待确认态：note-1 的提示消失，且尚未删除任何便签
    fireEvent.click(within(row2 as HTMLElement).getByRole("button", { name: "删除该便签" }));
    expect(within(row2 as HTMLElement).getByText("再点一次确认删除")).toBeTruthy();
    expect(mockInvoke).not.toHaveBeenCalledWith("delete_sticky_note", expect.anything());

    // 对 note-2 二次确认才真正删除
    fireEvent.click(within(row2 as HTMLElement).getByRole("button", { name: "确认删除该便签" }));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("delete_sticky_note", { id: "note-2" });
    });
  });

  it("确认态 3 秒超时后自动复位，不会误删", async () => {
    mockDefault();
    const { unmount } = render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const hiddenRow = screen.getByText("空白便签").closest("li");
    expect(hiddenRow).not.toBeNull();
    const row = hiddenRow as HTMLElement;
    const firstClickDelete = () => within(row).getByRole("button", { name: "删除该便签" });

    vi.useFakeTimers();
    try {
      // 首击进入待确认态
      fireEvent.click(firstClickDelete());
      expect(within(row).getByText("再点一次确认删除")).toBeTruthy();

      // 推进 3 秒：自动退出确认态，且未触发删除
      act(() => {
        vi.advanceTimersByTime(3000);
      });
      expect(within(row).queryByText("再点一次确认删除")).toBeNull();
      expect(mockInvoke).not.toHaveBeenCalledWith("delete_sticky_note", expect.anything());

      // 复位后再点击：仅重新进入确认态，仍未删除（仍需再一次二次确认）
      fireEvent.click(firstClickDelete());
      expect(within(row).getByText("再点一次确认删除")).toBeTruthy();
      expect(mockInvoke).not.toHaveBeenCalledWith("delete_sticky_note", expect.anything());

      // 仍在 fake timers 环境内卸载组件，避免挂起的定时器句柄泄漏给真实环境
      unmount();
    } finally {
      vi.useRealTimers();
    }
  });

  it("确认态下点击其他操作会退出确认态且不误删", async () => {
    mockDefault();
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const row1 = screen.getByText("买牛奶").closest("li");
    expect(row1).not.toBeNull();

    // note-1 进入待确认态
    fireEvent.click(within(row1 as HTMLElement).getByRole("button", { name: "删除该便签" }));
    expect(within(row1 as HTMLElement).getByText("再点一次确认删除")).toBeTruthy();

    // 转而点击该行的「收起」：退出确认态、执行收起，且不触发删除
    fireEvent.click(within(row1 as HTMLElement).getByRole("button", { name: "收起该便签" }));
    expect(within(row1 as HTMLElement).queryByText("再点一次确认删除")).toBeNull();
    expect(mockInvoke).not.toHaveBeenCalledWith("delete_sticky_note", expect.anything());
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("collect_sticky_note", { id: "note-1" });
    });
  });

  // 动作失败不能只留一行控制台日志：只读、磁盘满、权限变化时用户看不到任何
  // 界面变化，会以为操作生效，刷新列表后才发现便签没变。
  it("新建失败时显示可见错误，重试成功后提示消失", async () => {
    let failing = true;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(NOTES);
      if (command === "restore_pinned_notes") return Promise.resolve(1);
      if (command === "create_sticky_note" && failing)
        return Promise.reject(new Error("便利贴文件只读，无法保存"));
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    fireEvent.click(screen.getByRole("button", { name: "新建便利贴" }));

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toMatch(/新建便利贴失败/);
    expect(alert.textContent).toMatch(/便利贴文件只读/);
    // 列表照常显示：这是写入失败，不是读取失败
    expect(screen.getByText("买牛奶")).toBeTruthy();
    // 日志仍要留下（排查用）
    expect(consoleSpy).toHaveBeenCalledWith("新建便利贴失败:", expect.anything());

    // 别的动作成功不能顺手清掉它：新建到底有没有恢复，只有再点一次新建才知道
    fireEvent.click(screen.getByRole("button", { name: "收起该便签" }));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("collect_sticky_note", { id: "note-1" });
    });
    // 让成功回调的微任务落地后再断言，否则可能在状态更新前就检查了
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.getByRole("alert").textContent).toMatch(/新建便利贴失败/);

    // 恢复可写后重试同一动作：成功后上一条报错必须消失
    failing = false;
    fireEvent.click(screen.getByRole("button", { name: "新建便利贴" }));
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
    consoleSpy.mockRestore();
  });

  it("收起 / 删除 / 批量 / 隐藏失败同样有可见提示", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(NOTES);
      if (command === "restore_pinned_notes") return Promise.resolve(1);
      if (
        command === "collect_sticky_note" ||
        command === "collect_all_notes" ||
        command === "delete_sticky_note" ||
        command === "show_all_notes" ||
        command === "hide_sticky_notes_manager"
      ) {
        return Promise.reject(new Error("磁盘空间不足"));
      }
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    // 横幅点名是哪一张便签（note-1 首行「买牛奶」），多张便签时才知道该重试谁
    fireEvent.click(screen.getByRole("button", { name: "收起该便签" }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/收起便利贴失败（买牛奶）/);

    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toMatch(/唤出全部便利贴失败/);
    });

    fireEvent.click(screen.getByLabelText("收起全部便利贴"));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toMatch(/收起全部便利贴失败/);
    });

    // 删除需二次确认，第二次点击才真正调用后端；空白便签沿用列表里的占位说法
    const hiddenRow = screen.getByText("空白便签").closest("li") as HTMLElement;
    fireEvent.click(within(hiddenRow).getByRole("button", { name: "删除该便签" }));
    fireEvent.click(within(hiddenRow).getByRole("button", { name: "确认删除该便签" }));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toMatch(/删除便利贴失败（空白便签）/);
    });
    expect(screen.getByRole("alert").textContent).toMatch(/磁盘空间不足/);

    // 隐藏失败（window.hide() 报错）以前 .catch(() => {}) 完全静默
    fireEvent.click(screen.getByLabelText("隐藏管理窗"));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toMatch(/隐藏管理窗失败/);
    });
    consoleSpy.mockRestore();
  });

  // 挂载恢复已钉便签以前是 `.catch(() => {})`：失败完全静默，用户只看到桌面上少了便签。
  it("挂载时恢复已钉便签失败会显示提示而不是静默吞掉", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(NOTES);
      if (command === "restore_pinned_notes") return Promise.reject(new Error("读取配置失败"));
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);

    expect(await screen.findByText(/恢复已钉便利贴失败/)).toBeTruthy();
    expect(screen.getByRole("alert").textContent).toMatch(/读取配置失败/);
    expect(consoleSpy).toHaveBeenCalledWith("恢复已钉便利贴失败:", expect.anything());
    // 列表照常加载，不被恢复失败挡住
    expect(await screen.findByText("买牛奶")).toBeTruthy();
    consoleSpy.mockRestore();
  });

  // show_all_notes 对单张建窗失败不抛错、只把失败 id 放进返回值：非空时必须提示，
  // 否则列表刷新后全显示「已贴在桌面」，桌面上却少几张。
  it("唤出全部只出来一部分时提示还有几张没贴回桌面", async () => {
    const hiddenNotes = [{ ...NOTES[1] }, { ...NOTES[1], id: "note-3", content: "第三张便签" }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(hiddenNotes);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "show_all_notes") return Promise.resolve({ shown: 1, failed: ["note-3"] });
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    await screen.findByText("第三张便签");

    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toMatch(/唤出全部便利贴：有 1 张未能贴回桌面/);
    });
  });

  // 批量警告的失败项都补齐（不再处于已收起）后，随列表刷新自动撤掉，不能一直挂着。
  it("批量唤出的失败项补齐后警告自动消失", async () => {
    let list = [{ ...NOTES[1] }, { ...NOTES[1], id: "note-3", content: "第三张便签" }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "show_all_notes") return Promise.resolve({ shown: 1, failed: ["note-3"] });
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    await screen.findByText("第三张便签");

    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await screen.findByText(/唤出全部便利贴：有 1 张未能贴回桌面/);

    // 用户逐张重试成功：失败项变成已贴在桌面 → 列表刷新后警告不再成立
    list = [
      { ...list[0], visible: true },
      { ...list[1], visible: true },
    ];
    await act(async () => {
      emitMockEvent("sticky-notes-changed", null);
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
  });

  // 回滚也失败（数据仍 visible=true）的失败项不能靠列表状态判断是否解决；
  // 用户对它单张唤出成功时，成功回调要把它从警告清单里划掉。
  it("批量唤出失败的便签重新唤出成功后，警告从清单移除", async () => {
    // rollbackFailed 意味着回滚 visible=false 也失败：数据仍是 visible=true 的幽灵便签
    const list = [
      { ...NOTES[1], visible: true },
      { ...NOTES[1], id: "note-3", content: "第二张", visible: false },
    ];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes")
        return Promise.resolve({ shown: 0, failed: ["note-2"], rollbackFailed: ["note-2"] });
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    expect(await screen.findByText(/恢复已钉便利贴：有 1 张未能打开/)).toBeTruthy();

    // 幽灵便签显示为「已贴在桌面」（只有收起按钮），点行主体重新唤出
    fireEvent.click(screen.getByText("空白便签").closest("button") as HTMLElement);
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
  });

  // 单张唤出成功把批量失败清单收窄后，动作前发出的旧刷新（旧列表里该便签仍是已收起）
  // 不能把失败数量改回原值。
  it("单张唤出成功收窄失败清单后，动作前发出的旧刷新不会把数量改回去", async () => {
    let staleResolve: ((value: unknown) => void) | null = null;
    let holdNextList = false;
    const hidden = [{ ...NOTES[1] }, { ...NOTES[1], id: "note-3", content: "第三张便签" }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") {
        if (holdNextList) {
          holdNextList = false;
          return new Promise((resolve) => {
            staleResolve = resolve;
          });
        }
        return Promise.resolve(hidden);
      }
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "show_all_notes")
        return Promise.resolve({ shown: 0, failed: ["note-2", "note-3"] });
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    await screen.findByText("第三张便签");

    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await screen.findByText(/唤出全部便利贴：有 2 张未能贴回桌面/);

    // 开始一次刷新并挂起（模拟动作前发出的旧刷新）
    holdNextList = true;
    await act(async () => {
      emitMockEvent("sticky-notes-changed", null);
      await Promise.resolve();
    });
    expect(staleResolve).not.toBeNull();

    // 对 note-2 单张唤出成功：失败清单收窄为 1 张
    const row2 = screen.getByText("空白便签").closest("li") as HTMLElement;
    fireEvent.click(within(row2).getByRole("button", { name: "唤出该便签" }));
    await screen.findByText(/唤出全部便利贴：有 1 张未能贴回桌面/);

    // 旧刷新这时才返回（旧列表里 note-2 仍为已收起）：不能把数量改回 2
    await act(async () => {
      staleResolve!(hidden);
      await Promise.resolve();
    });
    expect(screen.getByRole("alert").textContent).toMatch(/有 1 张未能贴回桌面/);
  });

  // 单张唤出失败时后端会把便签回滚为已收起；此后「收起全部」成功也应清掉旧失败提示。
  it("单张唤出失败（已回滚收起）后，收起全部成功会清掉提示", async () => {
    const list = [{ ...NOTES[0] }, { ...NOTES[1] }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "show_sticky_note") return Promise.reject(new Error("建窗失败"));
      if (command === "collect_all_notes") return Promise.resolve();
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("空白便签");

    fireEvent.click(screen.getByRole("button", { name: "唤出该便签" }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/唤出便利贴失败/);

    fireEvent.click(screen.getByLabelText("收起全部便利贴"));
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
    consoleSpy.mockRestore();
  });

  // 单张唤出失败留下的提示，在整批唤出真正显示该便签后应被视为已解决，不能长期挂着。
  it("单张唤出失败后，整批唤出成功会清掉这条失败提示", async () => {
    const list = [{ ...NOTES[1] }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "show_sticky_note") return Promise.reject(new Error("建窗失败"));
      if (command === "show_all_notes")
        return Promise.resolve({ shown: 1, failed: [], shownIds: ["note-2"] });
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("空白便签");

    fireEvent.click(screen.getByRole("button", { name: "唤出该便签" }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/唤出便利贴失败/);

    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
    consoleSpy.mockRestore();
  });

  // 单张唤出失败且后端回滚也失败（记录仍 visible=true 却无窗口）时，「唤出全部」会跳过它；
  // 这次成功没显示它，不能因此把失败提示清掉。
  it("单张唤出失败的便签未被整批显示时不清掉失败提示", async () => {
    const list = [
      { ...NOTES[1], content: "幽灵便签", visible: true },
      { ...NOTES[1], id: "note-3", content: "第三张便签" },
    ];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "show_sticky_note") return Promise.reject(new Error("建窗失败"));
      if (command === "show_all_notes")
        return Promise.resolve({ shown: 1, failed: [], shownIds: ["note-3"] });
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("第三张便签");

    // 点已显示便签的行主体触发唤出（聚焦/重建窗口），模拟建窗失败
    fireEvent.click(screen.getByText("幽灵便签").closest("button") as HTMLElement);
    expect((await screen.findByRole("alert")).textContent).toMatch(/唤出便利贴失败/);

    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("show_all_notes");
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.getByRole("alert").textContent).toMatch(/唤出便利贴失败/);
    consoleSpy.mockRestore();
  });

  // 批量警告里的回滚失败项（数据 visible=true 的幽灵，界面只有行主体可点重试）
  // 被成功唤出后，应从警告清单里移除并撤掉横幅。
  it("回滚失败的批量警告在便签成功唤出后移除", async () => {
    const list = [{ ...NOTES[1], content: "幽灵便签", visible: true }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes")
        return Promise.resolve({ shown: 0, failed: ["note-2"], rollbackFailed: ["note-2"] });
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    expect(await screen.findByText(/恢复已钉便利贴：有 1 张未能打开/)).toBeTruthy();

    // 幽灵便签在列表里是 visible=true（只显示「收起该便签」），点行主体重新唤出
    fireEvent.click(screen.getByText("幽灵便签").closest("button") as HTMLElement);
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
  });

  // 批量唤出部分失败后，单张重试又失败不能丢掉其余失败项；再次重试成功要恢复批量警告。
  it("单张重试失败再成功不会丢掉批量失败清单", async () => {
    const list = [
      { ...NOTES[1], content: "第一张" },
      { ...NOTES[1], id: "note-3", content: "第二张" },
    ];
    let showCalls = 0;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "show_all_notes")
        return Promise.resolve({
          shown: 0,
          failed: ["note-2", "note-3"],
          rollbackFailed: [],
          shownIds: [],
        });
      if (command === "show_sticky_note") {
        showCalls += 1;
        return showCalls === 1 ? Promise.reject(new Error("建窗失败")) : Promise.resolve();
      }
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("第二张");

    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await screen.findByText(/唤出全部便利贴：有 2 张未能贴回桌面/);

    // 单张重试 note-2 失败：横幅换成单张失败，但另一张的失败清单要保留
    const row2 = screen.getByText("第一张").closest("li") as HTMLElement;
    fireEvent.click(within(row2).getByRole("button", { name: "唤出该便签" }));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toMatch(/唤出便利贴失败/);
    });

    // 再次重试成功：恢复批量警告，提示还剩 1 张未贴回
    fireEvent.click(within(row2).getByRole("button", { name: "唤出该便签" }));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toMatch(/唤出全部便利贴：有 1 张未能贴回桌面/);
    });
    consoleSpy.mockRestore();
  });

  // 批量警告之上又发生了别的单张失败：批量失败项被解决后刷新，只能清掉批量跟踪，
  // 不能把刚发生的单张失败提示一起清掉或改写文案。
  it("单张错误覆盖批量警告时，批量项解决不会清掉单张错误", async () => {
    let list = [
      { ...NOTES[1], content: "目标便签" },
      { ...NOTES[1], id: "note-3", content: "批量失败便签" },
    ];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "show_all_notes")
        return Promise.resolve({
          shown: 0,
          failed: ["note-3"],
          rollbackFailed: [],
          shownIds: [],
        });
      if (command === "show_sticky_note") return Promise.reject(new Error("建窗失败"));
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("批量失败便签");

    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await screen.findByText(/唤出全部便利贴：有 1 张未能贴回桌面/);

    // 对 note-2 单张唤出失败：横幅换成单张错误，同时继承 note-3 的批量跟踪
    const row2 = screen.getByText("目标便签").closest("li") as HTMLElement;
    fireEvent.click(within(row2).getByRole("button", { name: "唤出该便签" }));
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toMatch(/唤出便利贴失败/);
    });

    // note-3 被贴上桌面（批量失败项解决）：刷新只清掉批量跟踪，单张错误仍在
    list = [list[0], { ...list[1], visible: true }];
    await act(async () => {
      emitMockEvent("sticky-notes-changed", null);
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText("批量失败便签").closest("li")?.textContent).toContain("已贴在桌面");
    });
    expect(screen.getByRole("alert").textContent).toMatch(/唤出便利贴失败/);
    consoleSpy.mockRestore();
  });

  // 管理窗隐藏期间状态保留：重新显示会刷新并按列表对账，清掉「工具已禁用」这类
  // 重新启用后已不成立的状态。
  it("管理窗重新显示时清掉工具禁用旧提示", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(NOTES);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "collect_sticky_note") return Promise.reject(new Error("便利贴工具已禁用"));
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    fireEvent.click(screen.getByRole("button", { name: "收起该便签" }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/便利贴工具已禁用/);

    await act(async () => {
      emitMockEvent("sticky-manager-shown", null);
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
    consoleSpy.mockRestore();
  });

  // 回滚失败留下的幽灵便签（visible=true 但无窗口）会被后续「唤出全部」跳过；
  // 再次点击批量成功不能把这条尚未解决的警告清掉。
  it("再次唤出全部不会丢掉回滚失败的幽灵警告", async () => {
    const list = [
      { ...NOTES[1], content: "幽灵便签", visible: true },
      { ...NOTES[1], id: "note-3", content: "第三张便签" },
    ];
    let showAllCalls = 0;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "show_all_notes") {
        showAllCalls += 1;
        return Promise.resolve(
          showAllCalls === 1
            ? { shown: 0, failed: ["note-2"], rollbackFailed: ["note-2"], shownIds: [] }
            : { shown: 1, failed: [], rollbackFailed: [], shownIds: ["note-3"] },
        );
      }
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("第三张便签");

    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await screen.findByText(/唤出全部便利贴：有 1 张未能贴回桌面/);

    // 第二次批量成功只显示了 note-3；note-2 是幽灵，仍未被解决
    fireEvent.click(screen.getByLabelText("唤出全部便利贴"));
    await waitFor(() => {
      expect(mockInvoke.mock.calls.filter(([c]) => c === "show_all_notes").length).toBe(2);
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.getByRole("alert").textContent).toMatch(/有 1 张未能贴回桌面/);
    consoleSpy.mockRestore();
  });

  // 回滚失败的幽灵便签被「收起全部」置为已收起后，就不再是「未能打开」待解决项。
  it("回滚失败的警告在收起全部后随刷新消失", async () => {
    let list = [{ ...NOTES[1], visible: true }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes")
        return Promise.resolve({ shown: 0, failed: ["note-2"], rollbackFailed: ["note-2"] });
      if (command === "collect_all_notes") {
        list = [{ ...NOTES[1], visible: false }];
        return Promise.resolve();
      }
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    expect(await screen.findByText(/恢复已钉便利贴：有 1 张未能打开/)).toBeTruthy();

    fireEvent.click(screen.getByLabelText("收起全部便利贴"));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("collect_all_notes");
    });
    await act(async () => {
      emitMockEvent("sticky-notes-changed", null);
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.queryByRole("alert")).toBeNull();
    });
  });

  // 收起失败后即便列表显示已收起，提示也不自动消失（后端可能销毁/隐藏窗口与回滚
  // visible=true 都失败，数据虽 false 窗口仍在桌面）；由用户关闭或重试成功清除。
  it("收起失败的目标已收起时提示保留到手动关闭", async () => {
    let list = [{ ...NOTES[0] }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "collect_sticky_note") return Promise.reject(new Error("写盘失败"));
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    fireEvent.click(screen.getByRole("button", { name: "收起该便签" }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/收起便利贴失败/);

    // 用户随后在便签窗把它收起了：列表刷新后提示仍在
    list = [{ ...NOTES[0], visible: false }];
    await act(async () => {
      emitMockEvent("sticky-notes-changed", null);
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText("买牛奶").closest("li")?.textContent).toContain("已收起");
    });
    expect(screen.getByRole("alert").textContent).toMatch(/收起便利贴失败/);

    fireEvent.click(screen.getByRole("button", { name: "关闭错误提示" }));
    expect(screen.queryByRole("alert")).toBeNull();
    consoleSpy.mockRestore();
  });

  // 后端 restore 对单张建窗失败会回滚 visible=false 并把失败 id 随返回值带回，
  // 管理窗必须把「只恢复了一部分」说出来。
  it("挂载恢复只成功一部分时提示失败的便签", async () => {
    const list = [
      { ...NOTES[0], visible: false },
      { ...NOTES[1], visible: false },
    ];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes")
        return Promise.resolve({ shown: 0, failed: ["note-1"] });
      return Promise.resolve();
    });
    render(<StickyNoteManager />);
    expect(await screen.findByText(/恢复已钉便利贴：有 1 张未能打开/)).toBeTruthy();
  });

  // 挂载时首次 refresh 可能在恢复回滚前就发出：它拿到的旧快照（visible=true）不能
  // 把刚挂出的「恢复失败」警告清掉。
  it("动作完成前发出的刷新不能清掉刚挂出的失败警告", async () => {
    let resolveStaleList: (value: unknown) => void = () => {};
    let listCalls = 0;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") {
        listCalls += 1;
        // 第一次刷新（恢复完成前发起）挂起，稍后返回回滚前的快照
        if (listCalls === 1)
          return new Promise((resolve) => {
            resolveStaleList = resolve;
          });
        return Promise.resolve([{ ...NOTES[0], visible: false }]);
      }
      if (command === "restore_pinned_notes")
        return Promise.resolve({ shown: 0, failed: ["note-1"], rollbackFailed: [] });
      return Promise.resolve();
    });
    render(<StickyNoteManager />);

    // 恢复已结束、警告已挂出，但那次过期刷新还没返回
    expect(await screen.findByText(/恢复已钉便利贴：有 1 张未能打开/)).toBeTruthy();
    await act(async () => {
      resolveStaleList([{ ...NOTES[0], visible: true }]);
      await Promise.resolve();
    });
    // 旧快照把 note-1 当成已贴在桌面，但不能据此撤掉警告
    expect(screen.getByRole("alert").textContent).toMatch(/恢复已钉便利贴：有 1 张未能打开/);
  });

  // 连点两次「新建」：后一次成功、前一次失败晚到。前一次已经过期，
  // 不能把刚清掉的横幅重新挂出来 —— 用户会以为没建成，再点一次多出一张重复便签。
  it("同一动作的旧请求晚失败，不会在重试成功后重新弹提示", async () => {
    const createRequests: Array<{
      resolve: (value: unknown) => void;
      reject: (reason: unknown) => void;
    }> = [];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(NOTES);
      if (command === "restore_pinned_notes") return Promise.resolve(1);
      if (command === "create_sticky_note")
        return new Promise((resolve, reject) => {
          createRequests.push({ resolve, reject });
        });
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const newBtn = screen.getByRole("button", { name: "新建便利贴" });
    fireEvent.click(newBtn);
    fireEvent.click(newBtn);
    expect(createRequests.length).toBe(2);

    // 后一次先成功（此时还没有任何报错）
    await act(async () => {
      createRequests[1].resolve("note-2");
      await Promise.resolve();
    });
    expect(screen.queryByRole("alert")).toBeNull();

    // 前一次随后失败：属于过期尝试，不能把横幅挂出来
    await act(async () => {
      createRequests[0].reject(new Error("便利贴文件只读"));
      await Promise.resolve();
    });
    expect(screen.queryByRole("alert")).toBeNull();
    // 过期失败仍要进日志，排查时不能无声消失
    expect(consoleSpy).toHaveBeenCalledWith("新建便利贴失败:", expect.anything());
    consoleSpy.mockRestore();
  });

  // 同一动作连点两次且后一次先失败：用户关闭横幅后，前一次晚到的失败已被取代，
  // 不能再把横幅重新挂出来（用户没有做任何新操作）。
  it("被更晚尝试取代的旧失败，不会在关闭横幅后重新弹出", async () => {
    const collectRequests: Array<{
      resolve: (value: unknown) => void;
      reject: (reason: unknown) => void;
    }> = [];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(NOTES);
      if (command === "restore_pinned_notes") return Promise.resolve(1);
      if (command === "collect_sticky_note")
        return new Promise((resolve, reject) => {
          collectRequests.push({ resolve, reject });
        });
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const collectBtn = screen.getByRole("button", { name: "收起该便签" });
    fireEvent.click(collectBtn);
    fireEvent.click(collectBtn);
    expect(collectRequests.length).toBe(2);

    // 后一次先失败：横幅出现
    await act(async () => {
      collectRequests[1].reject(new Error("写盘失败"));
      await Promise.resolve();
    });
    expect(screen.getByRole("alert")).toBeTruthy();

    // 用户手动关闭
    fireEvent.click(screen.getByRole("button", { name: "关闭错误提示" }));
    expect(screen.queryByRole("alert")).toBeNull();

    // 前一次随后失败：已被后一次取代，不能再挂出来
    await act(async () => {
      collectRequests[0].reject(new Error("写盘失败"));
      await Promise.resolve();
    });
    expect(screen.queryByRole("alert")).toBeNull();
    // 过期失败仍要进日志（带目标便签，便于排查），不能无声消失
    expect(consoleSpy).toHaveBeenCalledWith("收起便利贴失败（买牛奶）:", expect.anything());
    consoleSpy.mockRestore();
  });

  // 重试进行中点了别的动作：那次成功不能让重试自己的成功「过期」，
  // 否则重试明明成功、横幅却永远挂着。
  it("重试进行中其他动作成功，不阻挡重试成功的清除", async () => {
    let resolveRetry: (value: unknown) => void = () => {};
    let createCalls = 0;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(NOTES);
      if (command === "restore_pinned_notes") return Promise.resolve(1);
      if (command === "create_sticky_note") {
        createCalls += 1;
        if (createCalls === 1) return Promise.reject(new Error("便利贴文件只读"));
        return new Promise((resolve) => {
          resolveRetry = resolve;
        });
      }
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const newBtn = screen.getByRole("button", { name: "新建便利贴" });
    fireEvent.click(newBtn);
    expect((await screen.findByRole("alert")).textContent).toMatch(/新建便利贴失败/);

    // 重试（挂起），期间对另一张便签执行收起并成功
    fireEvent.click(newBtn);
    fireEvent.click(screen.getByRole("button", { name: "收起该便签" }));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("collect_sticky_note", { id: "note-1" });
    });
    await act(async () => {
      await Promise.resolve();
    });
    // 新建尚未有结果，报错不能先被收起的成功抹掉
    expect(screen.getByRole("alert").textContent).toMatch(/新建便利贴失败/);

    // 重试成功：清除只与新建自己的尝试序号有关，不受收起那次影响
    await act(async () => {
      resolveRetry("note-2");
      await Promise.resolve();
    });
    expect(screen.queryByRole("alert")).toBeNull();
    consoleSpy.mockRestore();
  });

  // 同名动作作用于不同便签是两件事：A 收起失败后，B 收起成功不能替 A 说「已经好了」。
  // 关闭按钮是横幅的唯一手动出口（问题可能在别处已经处理掉）。
  it("不同便签上的同名动作成功不清掉失败提示，横幅可手动关闭", async () => {
    const twoPinned = [{ ...NOTES[0] }, { ...NOTES[1], content: "第二张便签", visible: true }];
    mockInvoke.mockImplementation((command: string, args?: unknown) => {
      if (command === "get_sticky_notes") return Promise.resolve(twoPinned);
      if (command === "restore_pinned_notes") return Promise.resolve(2);
      if (command === "collect_sticky_note" && (args as { id?: string })?.id === "note-1")
        return Promise.reject(new Error("写盘失败"));
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const row1 = screen.getByText("买牛奶").closest("li") as HTMLElement;
    const row2 = screen.getByText("第二张便签").closest("li") as HTMLElement;

    // note-1 收起失败
    fireEvent.click(within(row1).getByRole("button", { name: "收起该便签" }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/收起便利贴失败/);

    // note-2 收起成功：命令相同、目标不同，不能替 note-1 清掉报错
    fireEvent.click(within(row2).getByRole("button", { name: "收起该便签" }));
    await waitFor(() => {
      expect(mockInvoke).toHaveBeenCalledWith("collect_sticky_note", { id: "note-2" });
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.getByRole("alert").textContent).toMatch(/收起便利贴失败/);

    // 手动关闭：横幅消失，且不会顺手触发任何后端调用
    const callsBeforeDismiss = mockInvoke.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "关闭错误提示" }));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(mockInvoke.mock.calls.length).toBe(callsBeforeDismiss);
    consoleSpy.mockRestore();
  });

  // 目标便签在别处被删：列表刷新后，指向它的失败横幅不能继续挂着（还点名一张不存在的便签）。
  it("目标便签消失后，失败横幅随列表刷新自动清除", async () => {
    let list = [{ ...NOTES[0] }, { ...NOTES[1], content: "第二张便签", visible: true }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve(2);
      if (command === "collect_sticky_note") return Promise.reject(new Error("写盘失败"));
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const row1 = screen.getByText("买牛奶").closest("li") as HTMLElement;
    fireEvent.click(within(row1).getByRole("button", { name: "收起该便签" }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/收起便利贴失败（买牛奶）/);

    // 该便签在便签窗里被删除：列表刷新后已没有它
    list = [list[1]];
    await act(async () => {
      emitMockEvent("sticky-notes-changed", null);
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(screen.queryByText("买牛奶")).toBeNull();
    });
    expect(screen.queryByRole("alert")).toBeNull();
    consoleSpy.mockRestore();
  });

  // 列表还没刷新时便签已被删（后端返回「便利贴不存在」）：失败本身触发的刷新
  // 必须能按最新列表清掉这条错误，否则横幅会一直点名一张不存在的便签。
  it("失败触发的刷新发现目标已不存在时清掉错误", async () => {
    let list = [{ ...NOTES[0] }];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_sticky_notes") return Promise.resolve(list);
      if (command === "restore_pinned_notes") return Promise.resolve({ shown: 0, failed: [] });
      if (command === "collect_sticky_note") {
        // 操作失败的同时后端列表里已经没有这张便签
        list = [];
        return Promise.reject("便利贴不存在");
      }
      return Promise.resolve();
    });
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const row1 = screen.getByText("买牛奶").closest("li") as HTMLElement;
    fireEvent.click(within(row1).getByRole("button", { name: "收起该便签" }));

    await waitFor(() => {
      expect(screen.queryByText("买牛奶")).toBeNull();
    });
    expect(screen.queryByRole("alert")).toBeNull();
    consoleSpy.mockRestore();
  });

  // 管理窗同样是无边框窗（decorations:false），没有原生标题栏。
  // 标题栏缺拖拽面时整窗完全无法移动（位置记忆也就永远只记得创建坐标），
  // 这里钉住：标题栏任意非按钮处都能拖，按钮仍然是点击目标。
  it("标题栏可拖动整窗，按钮不抢拖拽", async () => {
    mockDefault();
    render(<StickyNoteManager />);
    await screen.findByText("买牛奶");

    const header = document.querySelector(".snm-header") as HTMLElement;
    expect(header).toBeTruthy();

    // 标题文字是子元素，命中元素不是按钮 → 可拖
    fireEvent.mouseDown(within(header).getByText("便利贴"));
    expect(mockStartDragging).toHaveBeenCalledTimes(1);

    // 标题栏自身（左右两端的留白）→ 可拖
    fireEvent.mouseDown(header);
    expect(mockStartDragging).toHaveBeenCalledTimes(2);

    // 「新建 / 唤出全部 / 收起全部 / 隐藏」是点击目标，不能被拖拽吃掉
    fireEvent.mouseDown(screen.getByLabelText("新建便利贴"));
    fireEvent.mouseDown(screen.getByLabelText("唤出全部便利贴"));
    fireEvent.mouseDown(screen.getByLabelText("收起全部便利贴"));
    fireEvent.mouseDown(screen.getByLabelText("隐藏管理窗"));
    expect(mockStartDragging).toHaveBeenCalledTimes(2);

    // 右键不进入拖拽
    fireEvent.mouseDown(header, { button: 2 });
    expect(mockStartDragging).toHaveBeenCalledTimes(2);
  });
});
