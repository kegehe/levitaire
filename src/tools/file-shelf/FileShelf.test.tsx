import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import FileShelf from "./FileShelf";
import { clearMockListeners, emitMockEvent } from "../../test/tauri-mock";

const mockInvoke = vi.mocked(invoke);

const items = ["a", "b", "c"].map((id) => ({
  id,
  kind: "reference" as const,
  name: `${id}.txt`,
  path: `D:\\${id}.txt`,
  isDir: false,
  size: 1,
  addedAt: "2026-10-30T00:00:00Z",
  missing: false,
}));

const rect = (left: number, top: number, width: number, height: number) =>
  ({
    left,
    top,
    width,
    height,
    right: left + width,
    bottom: top + height,
    x: left,
    y: top,
    toJSON: () => ({}),
  }) as DOMRect;

/** happy-dom 不做布局：按两列三行的槽位补上矩形，元素换位后按当前 DOM 索引取。 */
function stubLayout(container: HTMLElement) {
  const panel = container.querySelector(".file-shelf") as HTMLElement;
  const grid = container.querySelector(".file-shelf-grid") as HTMLElement;
  panel.getBoundingClientRect = () => rect(0, 0, 320, 500);
  grid.getBoundingClientRect = () => rect(0, 44, 320, 378);
  for (const child of Array.from(grid.children)) {
    child.getBoundingClientRect = () => {
      const index = Array.from(grid.children).indexOf(child);
      return rect(index % 2 === 0 ? 0 : 160, 44 + Math.floor(index / 2) * 125, 150, 116);
    };
  }
  return grid;
}

/** happy-dom 没有滚动盒模型：给出可滚动高度，并让 scrollTop 可读可写。 */
function stubScroll(grid: HTMLElement) {
  let scrollTop = 0;
  Object.defineProperty(grid, "scrollHeight", { configurable: true, value: 1000 });
  Object.defineProperty(grid, "clientHeight", { configurable: true, value: 378 });
  Object.defineProperty(grid, "scrollTop", {
    configurable: true,
    get: () => scrollTop,
    set: (value: number) => {
      scrollTop = Math.max(0, Math.min(500, value));
    },
  });
}

describe("FileShelf 拖拽排序", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    mockInvoke.mockImplementation((command) => {
      if (command === "shelf_list") {
        return Promise.resolve({ items, collapsed: false, notice: null });
      }
      return Promise.resolve(undefined);
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("在面板内拖动卡片会重排并写回清单", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    stubLayout(container);
    const cards = Array.from(container.querySelectorAll(".file-card"));

    fireEvent.pointerDown(cards[0], { button: 0, pointerId: 1, clientX: 10, clientY: 50 });
    fireEvent.pointerMove(window, { pointerId: 1, clientX: 200, clientY: 60 });
    fireEvent.pointerUp(window, { pointerId: 1, clientX: 200, clientY: 60 });

    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith("shelf_reorder", { ids: ["b", "a", "c"] }),
    );
    expect(mockInvoke).not.toHaveBeenCalledWith("shelf_begin_drag", expect.anything());
  });

  it("从卡片直接拖出面板仍然开始拖出，不提交排序", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    stubLayout(container);
    const cards = Array.from(container.querySelectorAll(".file-card"));

    fireEvent.pointerDown(cards[0], { button: 0, pointerId: 2, clientX: 10, clientY: 50 });
    fireEvent.pointerMove(window, { pointerId: 2, clientX: 700, clientY: 60 });

    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith("shelf_begin_drag", { ids: ["a"] }),
    );
    expect(mockInvoke).not.toHaveBeenCalledWith("shelf_reorder", expect.anything());
  });

  it("多选拖出时跳过失效条目", async () => {
    const withDead = [
      ...items,
      { ...items[0], id: "dead", name: "dead.txt", path: "D:\\dead.txt", missing: true },
    ];
    mockInvoke.mockImplementation((command) =>
      command === "shelf_list"
        ? Promise.resolve({ items: withDead, collapsed: false, notice: null })
        : Promise.resolve(undefined),
    );
    const { container } = render(<FileShelf />);
    await screen.findByText("dead.txt");
    stubLayout(container);
    const cards = Array.from(container.querySelectorAll(".file-card"));

    fireEvent.click(cards[0]);
    fireEvent.click(cards[3], { ctrlKey: true });
    expect(container.querySelectorAll(".file-card.is-selected")).toHaveLength(2);

    fireEvent.pointerDown(cards[0], { button: 0, pointerId: 6, clientX: 10, clientY: 50 });
    fireEvent.pointerMove(window, { pointerId: 6, clientX: 700, clientY: 60 });

    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith("shelf_begin_drag", { ids: ["a"] }),
    );
  });

  it("只拖失效条目时不调用后端拖出", async () => {
    const dead = [{ ...items[0], id: "dead", name: "dead.txt", missing: true }];
    mockInvoke.mockImplementation((command) =>
      command === "shelf_list"
        ? Promise.resolve({ items: dead, collapsed: false, notice: null })
        : Promise.resolve(undefined),
    );
    const { container } = render(<FileShelf />);
    await screen.findByText("dead.txt");
    stubLayout(container);
    const card = container.querySelector(".file-card") as HTMLElement;

    fireEvent.click(card);
    fireEvent.pointerDown(card, { button: 0, pointerId: 7, clientX: 10, clientY: 50 });
    fireEvent.pointerMove(window, { pointerId: 7, clientX: 700, clientY: 60 });

    expect(mockInvoke).not.toHaveBeenCalledWith("shelf_begin_drag", expect.anything());
    await waitFor(() => expect(screen.getByText("「dead.txt」找不到了")).toBeTruthy());
  });

  it("拖出失败后刷新清单，让失效标记及时更新", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    stubLayout(container);
    const cards = Array.from(container.querySelectorAll(".file-card"));
    const listCalls = () =>
      mockInvoke.mock.calls.filter(([command]) => command === "shelf_list").length;

    // 模拟文件在窗口打开期间被删：清单里还是 missing: false，后端拖出时才发现。
    mockInvoke.mockImplementation((command) => {
      if (command === "shelf_list") {
        return Promise.resolve({
          items: [{ ...items[0], missing: true }, items[1], items[2]],
          collapsed: false,
          notice: null,
        });
      }
      if (command === "shelf_begin_drag") return Promise.reject("「a.txt」找不到了");
      return Promise.resolve(undefined);
    });
    const before = listCalls();

    fireEvent.pointerDown(cards[0], { button: 0, pointerId: 8, clientX: 10, clientY: 50 });
    fireEvent.pointerMove(window, { pointerId: 8, clientX: 700, clientY: 60 });

    await waitFor(() => expect(listCalls()).toBe(before + 1));
    expect(screen.getByText("「a.txt」找不到了")).toBeTruthy();
    expect(container.querySelectorAll(".file-card.is-dead")).toHaveLength(1);
  });

  it("拖出成功后也刷新清单，让失效标记及时更新", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    stubLayout(container);
    const cards = Array.from(container.querySelectorAll(".file-card"));
    const listCalls = () =>
      mockInvoke.mock.calls.filter(([command]) => command === "shelf_list").length;
    const before = listCalls();

    fireEvent.pointerDown(cards[0], { button: 0, pointerId: 9, clientX: 10, clientY: 50 });
    fireEvent.pointerMove(window, { pointerId: 9, clientX: 700, clientY: 60 });

    await waitFor(() =>
      expect(mockInvoke).toHaveBeenCalledWith("shelf_begin_drag", { ids: ["a"] }),
    );
    // 后端会跳过拖出时才发现已失效的条目，拖完必须重新读清单才能把它们标成失效。
    await waitFor(() => expect(listCalls()).toBe(before + 1));
  });

  it("排序中按 Esc 恢复原顺序且不写回", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    stubLayout(container);
    const cards = Array.from(container.querySelectorAll(".file-card"));

    fireEvent.pointerDown(cards[0], { button: 0, pointerId: 3, clientX: 10, clientY: 50 });
    fireEvent.pointerMove(window, { pointerId: 3, clientX: 200, clientY: 60 });
    expect(container.querySelectorAll(".file-card-name")[0].textContent).toBe("b.txt");

    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.pointerUp(window, { pointerId: 3, clientX: 200, clientY: 60 });

    expect(container.querySelectorAll(".file-card-name")[0].textContent).toBe("a.txt");
    expect(mockInvoke).not.toHaveBeenCalledWith("shelf_reorder", expect.anything());
  });

  it("Shift 点选按当前显示顺序选中区间", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    const cards = Array.from(container.querySelectorAll(".file-card"));

    fireEvent.click(cards[0]);
    expect(container.querySelectorAll(".file-card.is-selected")).toHaveLength(1);
    fireEvent.click(cards[2], { shiftKey: true });
    expect(container.querySelectorAll(".file-card.is-selected")).toHaveLength(3);
  });

  it("点面板空白处取消选择", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    const cards = Array.from(container.querySelectorAll(".file-card"));

    fireEvent.click(cards[1]);
    expect(container.querySelectorAll(".file-card.is-selected")).toHaveLength(1);
    fireEvent.click(container.querySelector(".file-shelf") as HTMLElement);
    expect(container.querySelectorAll(".file-card.is-selected")).toHaveLength(0);
  });

  it("排序结束补发的根节点 click 不清掉选择", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    stubLayout(container);
    const cards = Array.from(container.querySelectorAll(".file-card"));

    fireEvent.click(cards[0]);
    fireEvent.pointerDown(cards[0], { button: 0, pointerId: 5, clientX: 10, clientY: 50 });
    fireEvent.pointerMove(window, { pointerId: 5, clientX: 200, clientY: 60 });
    fireEvent.pointerUp(window, { pointerId: 5, clientX: 200, clientY: 60 });

    // pointer capture 会把紧随排序的 click 目标改成面板根节点，不能当成空白点击
    fireEvent.click(container.querySelector(".file-shelf") as HTMLElement);
    expect(container.querySelectorAll(".file-card.is-selected")).toHaveLength(1);
  });

  it("双击卡片用系统默认程序打开", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    const cards = Array.from(container.querySelectorAll(".file-card"));

    fireEvent.doubleClick(cards[0]);
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith("shelf_open", { id: "a" }));
  });

  it("双击失效条目不会尝试打开", async () => {
    const broken = [{ ...items[0], id: "dead", name: "dead.txt", missing: true }];
    mockInvoke.mockImplementation((command) =>
      command === "shelf_list"
        ? Promise.resolve({ items: broken, collapsed: false, notice: null })
        : Promise.resolve(undefined),
    );
    const { container } = render(<FileShelf />);
    await screen.findByText("dead.txt");

    fireEvent.doubleClick(container.querySelector(".file-card") as HTMLElement);
    expect(mockInvoke).not.toHaveBeenCalledWith("shelf_open", expect.anything());
  });

  it("tooltip 带文件大小和双击打开提示", async () => {
    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    const name = container.querySelector(".file-card-name");

    expect(name).toHaveAttribute("title", expect.stringContaining("1 B"));
    expect(name).toHaveAttribute("title", expect.stringContaining("双击打开"));
  });

  it("拖到列表下边缘会自动滚动", async () => {
    const frames: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((callback) => {
      frames.push(callback);
      return frames.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});

    const { container } = render(<FileShelf />);
    await screen.findByText("a.txt");
    const grid = stubLayout(container);
    stubScroll(grid);
    const cards = Array.from(container.querySelectorAll(".file-card"));

    fireEvent.pointerDown(cards[0], { button: 0, pointerId: 4, clientX: 10, clientY: 50 });
    // 列表下边缘（grid bottom = 422），进入自动滚动区
    fireEvent.pointerMove(window, { pointerId: 4, clientX: 200, clientY: 420 });
    expect(frames.length).toBeGreaterThan(0);

    act(() => frames[0](16));
    expect(grid.scrollTop).toBeGreaterThan(0);

    fireEvent.pointerUp(window, { pointerId: 4, clientX: 200, clientY: 420 });
  });
});

describe("FileShelf 缩略图请求", () => {
  const mediaItems = [
    { id: "img1", name: "img1.png" },
    { id: "img2", name: "img2.jpg" },
    { id: "null", name: "null.png" },
    { id: "err", name: "err.mp4" },
  ].map(({ id, name }) => ({
    id,
    kind: "reference" as const,
    name,
    path: `D:\\${name}`,
    isDir: false,
    size: 1,
    addedAt: "2026-10-30T00:00:00Z",
    missing: false,
  }));

  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    mockInvoke.mockImplementation((command, args) => {
      if (command === "shelf_list") {
        // 每次调用返回新数组，模拟 IPC 反序列化（同引用会被 React 跳过更新）
        return Promise.resolve({
          items: mediaItems.map((item) => ({ ...item })),
          collapsed: false,
          notice: null,
        });
      }
      if (command === "shelf_thumbnail") {
        const { id } = args as { id: string };
        if (id === "null") return Promise.resolve(null);
        if (id === "err") return Promise.reject("提取失败");
        return Promise.resolve(`data:image/jpeg;base64,${id}`);
      }
      return Promise.resolve(undefined);
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  const thumbCalls = (id: string) =>
    mockInvoke.mock.calls.filter(
      ([command, args]) => command === "shelf_thumbnail" && (args as { id: string }).id === id,
    ).length;

  it("其余缩略图完成不会让失败条目重复请求，刷新后才重试", async () => {
    render(<FileShelf />);
    await waitFor(() => {
      expect(thumbCalls("img1")).toBe(1);
      expect(thumbCalls("img2")).toBe(1);
      expect(thumbCalls("null")).toBe(1);
      expect(thumbCalls("err")).toBe(1);
    });
    // 成功结果陆续写入后不应再次触发失败条目（或任何条目）的请求
    await act(async () => {
      await Promise.resolve();
    });
    expect(thumbCalls("null")).toBe(1);
    expect(thumbCalls("err")).toBe(1);
    expect(thumbCalls("img1")).toBe(1);

    // 刷新清单（文件可能已变化）：失败条目的结果不再缓存，允许重试
    await act(async () => {
      emitMockEvent("file-shelf-changed", []);
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(thumbCalls("null")).toBe(2);
      expect(thumbCalls("err")).toBe(2);
    });
    expect(thumbCalls("img1")).toBe(1);
    expect(thumbCalls("img2")).toBe(1);
  });
});

describe("FileShelf 清空确认", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    mockInvoke.mockImplementation((command) => {
      if (command === "shelf_list") {
        return Promise.resolve({ items, collapsed: false, notice: null });
      }
      return Promise.resolve(undefined);
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("点清空先弹确认，取消不清空，确认才执行 shelf_clear", async () => {
    render(<FileShelf />);
    await screen.findByText("a.txt");

    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    const dialog = screen.getByRole("alertdialog");
    // 测试数据 3 条全是引用：数量按当前清单实时计算
    expect(within(dialog).getByText(/0 个副本/)).toBeTruthy();
    expect(mockInvoke).not.toHaveBeenCalledWith("shelf_clear");

    // 取消：弹窗关闭，不清空
    fireEvent.click(within(dialog).getByRole("button", { name: "取消" }));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(mockInvoke).not.toHaveBeenCalledWith("shelf_clear");

    // 再打开并确认：执行 shelf_clear，弹窗关闭
    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "清空" }));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    await waitFor(() => expect(mockInvoke).toHaveBeenCalledWith("shelf_clear"));
  });
});

describe("FileShelf 底部提示", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    mockInvoke.mockImplementation((command) => {
      if (command === "shelf_list") {
        return Promise.resolve({ items, collapsed: false, notice: null });
      }
      if (command === "shelf_paste") {
        return Promise.reject("剪贴板里没有文件或图片");
      }
      return Promise.resolve(undefined);
    });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  /** Ctrl+V 走一条拒绝路径，等异步的 showMessage 落到 DOM 上。 */
  const pasteRejected = () =>
    act(async () => {
      fireEvent.keyDown(window, { key: "v", ctrlKey: true });
    });

  it("拒绝原因在窗口底部停两秒后自动消失", async () => {
    render(<FileShelf />);
    await screen.findByText("a.txt");

    vi.useFakeTimers();
    await pasteRejected();
    expect(screen.getByText("剪贴板里没有文件或图片")).toBeTruthy();

    act(() => vi.advanceTimersByTime(1999));
    expect(screen.getByText("剪贴板里没有文件或图片")).toBeTruthy();

    act(() => vi.advanceTimersByTime(1));
    expect(screen.queryByText("剪贴板里没有文件或图片")).toBeNull();
  });

  it("同一句提示连续出现时重新计时，而不是沿用上一次的剩余时间", async () => {
    render(<FileShelf />);
    await screen.findByText("a.txt");

    vi.useFakeTimers();
    await pasteRejected();
    act(() => vi.advanceTimersByTime(1500));

    await pasteRejected();
    act(() => vi.advanceTimersByTime(1000));
    expect(screen.getByText("剪贴板里没有文件或图片")).toBeTruthy();

    act(() => vi.advanceTimersByTime(1000));
    expect(screen.queryByText("剪贴板里没有文件或图片")).toBeNull();
  });
});
