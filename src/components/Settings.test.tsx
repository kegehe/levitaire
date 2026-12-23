import { act, render, screen, fireEvent, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { clearMockListeners, emitMockEvent, emitMockFocus } from "../test/tauri-mock";
import Settings from "./Settings";
import { DEFAULT_FEATURE_IDS, DEFAULT_FEATURE_ORDER } from "../constants/toolbarFeatures";

const mockInvoke = vi.mocked(invoke);

/** happy-dom 的 DragEvent 构造不传递 clientY，改用 MouseEvent 模拟拖拽（事件名一致，React 按事件名委托，效果一致） */
function dispatchDrag(el: Element, type: string, clientY: number) {
  el.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, clientY }));
}

describe("Settings 悬浮窗位置恢复", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
    mockInvoke.mockResolvedValue("");
  });

  it("渲染悬浮窗位置恢复分区及悬浮窗入口", async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.getByText("悬浮窗位置")).toBeInTheDocument();
    expect(screen.getByText("悬浮球")).toBeInTheDocument();
    expect(screen.getAllByText("系统监控").length).toBeGreaterThanOrEqual(1);
    // 番茄钟已并入时间工具，不再有独立的窗口位置入口
    expect(screen.getAllByText("时间工具").length).toBeGreaterThanOrEqual(1);
    // 悬浮球 / 系统监控 / 时间工具 / 待办清单 / 系统清理 / 便利贴
    expect(screen.getAllByText("系统清理").length).toBeGreaterThanOrEqual(1);
    expect(screen.getAllByText("便利贴").length).toBeGreaterThanOrEqual(1);
    expect(screen.getAllByText("文件暂存架").length).toBeGreaterThanOrEqual(1);
    expect(screen.getAllByRole("button", { name: "恢复默认位置" })).toHaveLength(7);
    expect(screen.getByRole("button", { name: "全部恢复默认位置" })).toBeInTheDocument();
  });

  it("配置文件读取失败时在设置页顶部提示本次运行不会保存", async () => {
    const notice = "配置文件读取失败（拒绝访问）。为避免覆盖原数据，本次运行不会保存任何修改";
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_config_storage_notice") return Promise.resolve(notice);
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.getByRole("alert")).toHaveTextContent(notice);
  });

  it("自启动项指向失效路径时显示未开启并提示重新开启", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve({ enabled: false, stale: true });
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.getByLabelText("开机自启动")).not.toBeChecked();
    expect(screen.getByText("自启动项指向的不是当前程序，请重新开启")).toBeInTheDocument();
  });

  it("重新开启自启动成功后清除失效提示", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve({ enabled: false, stale: true });
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.getByText("自启动项指向的不是当前程序，请重新开启")).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
    });

    expect(mockInvoke).toHaveBeenCalledWith("set_auto_start", { enable: true });
    expect(screen.getByLabelText("开机自启动")).toBeChecked();
    expect(screen.queryByText("自启动项指向的不是当前程序，请重新开启")).not.toBeInTheDocument();
  });

  it("重新开启自启动失败时显示错误并恢复开关", async () => {
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve({ enabled: false, stale: true });
      if (command === "set_auto_start") return Promise.reject(new Error("写注册表失败"));
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
    });

    expect(screen.getByLabelText("开机自启动")).not.toBeChecked();
    expect(screen.getByText("设置失败")).toBeInTheDocument();
    // 错误提示优先于失效提示，避免同时堆两条文案
    expect(screen.queryByText("自启动项指向的不是当前程序，请重新开启")).not.toBeInTheDocument();
  });

  it("重新聚焦设置窗口时重读自启动状态", async () => {
    let autoStartStatus = { enabled: false, stale: true };
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve(autoStartStatus);
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.getByLabelText("开机自启动")).not.toBeChecked();
    expect(screen.getByText("自启动项指向的不是当前程序，请重新开启")).toBeInTheDocument();

    // 模拟窗口隐藏期间用户重装了程序并重新开启自启动
    autoStartStatus = { enabled: true, stale: false };
    await act(async () => {
      emitMockFocus(false);
      emitMockFocus(true);
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByLabelText("开机自启动")).toBeChecked();
    expect(screen.queryByText("自启动项指向的不是当前程序，请重新开启")).not.toBeInTheDocument();
  });

  it("重新聚焦刷新成功后清除之前的设置失败提示", async () => {
    let setFails = true;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve({ enabled: false, stale: false });
      if (command === "set_auto_start") {
        return setFails ? Promise.reject(new Error("写注册表失败")) : Promise.resolve("");
      }
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
    });
    expect(screen.getByText("设置失败")).toBeInTheDocument();

    // 窗口隐藏后重新打开：刷新读到了真实状态，失败提示应随之消失
    setFails = false;
    await act(async () => {
      emitMockFocus(false);
      emitMockFocus(true);
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.queryByText("设置失败")).not.toBeInTheDocument();
  });

  it("在途的状态刷新不会覆盖用户刚切换的开关", async () => {
    let resolveInitialStatus: (status: { enabled: boolean; stale: boolean }) => void = () => {};
    let firstRequest = true;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") {
        if (firstRequest) {
          firstRequest = false;
          return new Promise((resolve) => {
            resolveInitialStatus = resolve;
          });
        }
        return Promise.resolve({ enabled: false, stale: false });
      }
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    // 初始状态读取尚未返回时，用户主动开启自启动
    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
    });
    expect(screen.getByLabelText("开机自启动")).toBeChecked();

    // 迟到的旧响应（关闭状态）不能把开关改回去
    await act(async () => {
      resolveInitialStatus({ enabled: false, stale: true });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByLabelText("开机自启动")).toBeChecked();
    expect(screen.queryByText("自启动项指向的不是当前程序，请重新开启")).not.toBeInTheDocument();
  });

  it("连续切换自启动时写入按顺序串行执行", async () => {
    const pendingWrites: Array<() => void> = [];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve({ enabled: false, stale: false });
      if (command === "set_auto_start") {
        return new Promise<void>((resolve) => {
          pendingWrites.push(() => resolve());
        });
      }
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(pendingWrites).toHaveLength(1);

    // 第一次写入尚未完成时再次切换：第二次写入必须排队等待
    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(pendingWrites).toHaveLength(1);

    await act(async () => {
      pendingWrites[0]();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(pendingWrites).toHaveLength(2);

    await act(async () => {
      pendingWrites[1]();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(mockInvoke).toHaveBeenCalledWith("set_auto_start", { enable: true });
    expect(mockInvoke).toHaveBeenCalledWith("set_auto_start", { enable: false });
    expect(screen.getByLabelText("开机自启动")).not.toBeChecked();
  });

  it("写入在途时到达的刷新不会导致写入成功结果被丢弃", async () => {
    const pendingWrites: Array<() => void> = [];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve({ enabled: false, stale: true });
      if (command === "set_auto_start") {
        return new Promise<void>((resolve) => {
          pendingWrites.push(() => resolve());
        });
      }
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.getByText("自启动项指向的不是当前程序，请重新开启")).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
      await Promise.resolve();
    });

    // 写入未完成时窗口聚焦触发刷新：该快照是写入前的旧值，应被丢弃
    await act(async () => {
      emitMockFocus(false);
      emitMockFocus(true);
      await Promise.resolve();
      await Promise.resolve();
    });

    await act(async () => {
      pendingWrites[0]();
      await Promise.resolve();
      await Promise.resolve();
    });

    // 写入成功仍然有效：开关保持勾选，失效提示清除
    expect(screen.getByLabelText("开机自启动")).toBeChecked();
    expect(screen.queryByText("自启动项指向的不是当前程序，请重新开启")).not.toBeInTheDocument();
  });

  it("较早发出的刷新响应晚到时不会覆盖较新的结果", async () => {
    let resolveFirstStatus: (status: { enabled: boolean; stale: boolean }) => void = () => {};
    let requestCount = 0;
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") {
        requestCount += 1;
        if (requestCount === 1) {
          return new Promise((resolve) => {
            resolveFirstStatus = resolve;
          });
        }
        return Promise.resolve({ enabled: true, stale: false });
      }
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    // 第二次刷新（聚焦）先返回，开关变为开启
    await act(async () => {
      emitMockFocus(false);
      emitMockFocus(true);
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByLabelText("开机自启动")).toBeChecked();

    // 第一次刷新的迟到响应（关闭 + 失效）必须被丢弃
    await act(async () => {
      resolveFirstStatus({ enabled: false, stale: true });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByLabelText("开机自启动")).toBeChecked();
    expect(screen.queryByText("自启动项指向的不是当前程序，请重新开启")).not.toBeInTheDocument();
  });

  it("隐藏时停在其它页签，重新聚焦后切回通用页会重读状态", async () => {
    let autoStartStatus = { enabled: false, stale: false };
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve(autoStartStatus);
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    // 切到 AI 页签后关闭窗口；期间注册表值被外部改坏
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "AI 配置" }));
      await Promise.resolve();
    });
    autoStartStatus = { enabled: false, stale: true };
    await act(async () => {
      emitMockFocus(false);
      emitMockFocus(true);
      await Promise.resolve();
      await Promise.resolve();
    });

    // 重新打开窗口后再切回通用页：必须重读，而不是沿用旧快照
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "通用" }));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByText("自启动项指向的不是当前程序，请重新开启")).toBeInTheDocument();
  });

  it("写入成功后到达的旧刷新快照不会把开关改回去", async () => {
    let resolveStaleRefresh: (status: { enabled: boolean; stale: boolean }) => void = () => {};
    let getCount = 0;
    const pendingWrites: Array<() => void> = [];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") {
        getCount += 1;
        if (getCount === 1) return Promise.resolve({ enabled: false, stale: false });
        return new Promise((resolve) => {
          resolveStaleRefresh = resolve;
        });
      }
      if (command === "set_auto_start") {
        return new Promise<void>((resolve) => {
          pendingWrites.push(() => resolve());
        });
      }
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
      await Promise.resolve();
    });
    // 写入在途时发起刷新；刷新响应稍后才到
    await act(async () => {
      emitMockFocus(false);
      emitMockFocus(true);
      await Promise.resolve();
      await Promise.resolve();
    });

    await act(async () => {
      pendingWrites[0]();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByLabelText("开机自启动")).toBeChecked();

    // 这个快照是写入前读取的旧值，即使此时写入已完成也必须丢弃
    await act(async () => {
      resolveStaleRefresh({ enabled: false, stale: true });
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByLabelText("开机自启动")).toBeChecked();
    expect(screen.queryByText("自启动项指向的不是当前程序，请重新开启")).not.toBeInTheDocument();
  });

  it("连续两次写入都失败时回到注册表真实状态", async () => {
    const pendingWrites: Array<{ resolve: () => void; reject: () => void }> = [];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve({ enabled: false, stale: false });
      if (command === "set_auto_start") {
        return new Promise<void>((resolve, reject) => {
          pendingWrites.push({ resolve: () => resolve(), reject: () => reject(new Error("失败")) });
        });
      }
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    // 快速开关两次：两次写入都失败
    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByLabelText("开机自启动")).not.toBeChecked();
    expect(pendingWrites).toHaveLength(1);

    await act(async () => {
      pendingWrites[0].reject();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(pendingWrites).toHaveLength(2);

    await act(async () => {
      pendingWrites[1].reject();
      await Promise.resolve();
      await Promise.resolve();
    });

    // 注册表从未被改动（仍为关闭），界面不能停在勾选状态
    expect(screen.getByLabelText("开机自启动")).not.toBeChecked();
    expect(screen.getByText("设置失败")).toBeInTheDocument();
  });

  it("前一次写入成功、后一次失败时回滚到注册表真实状态", async () => {
    const pendingWrites: Array<{ resolve: () => void; reject: () => void }> = [];
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_auto_start") return Promise.resolve({ enabled: false, stale: false });
      if (command === "set_auto_start") {
        return new Promise<void>((resolve, reject) => {
          pendingWrites.push({ resolve: () => resolve(), reject: () => reject(new Error("失败")) });
        });
      }
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    // 快速开→关：第二次写入排队
    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(screen.getByLabelText("开机自启动"));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(pendingWrites).toHaveLength(1);

    // 第一次（开启）成功：虽然版本已过期，也必须记住注册表已是开启
    await act(async () => {
      pendingWrites[0].resolve();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(pendingWrites).toHaveLength(2);

    // 第二次（关闭）失败：回滚到注册表真实状态（开启），而不是界面上的关闭
    await act(async () => {
      pendingWrites[1].reject();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByLabelText("开机自启动")).toBeChecked();
    expect(screen.getByText("设置失败")).toBeInTheDocument();
  });

  it("悬浮窗位置的说明文案与下方入口逐项一致，不再提及已并入的番茄钟", async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    const hint = screen.getByText(/会记住上次拖拽的位置/);
    // 文案由 WINDOW_POSITION_TARGETS 派生，顺序、顿号分隔与名称都应与下方入口一致
    expect(hint.textContent).toMatch(
      /^悬浮球、系统监控、时间工具、待办清单、系统清理、便利贴、文件暂存架会记住/,
    );
    expect(hint.textContent).not.toContain("番茄钟");
  });

  it("点击单个悬浮窗的恢复按钮时调用后端清除记忆", async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    const resetButtons = screen.getAllByRole("button", { name: "恢复默认位置" });
    await act(async () => {
      fireEvent.click(resetButtons[0]);
      await Promise.resolve();
    });

    expect(mockInvoke).toHaveBeenCalledWith("reset_window_position", { id: "orb" });
  });

  it("切换剪贴板历史开关时保存独立的启用状态", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_history_limit") return Promise.resolve(5);
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_snippets_enabled") return Promise.resolve(true);
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("switch", { name: "剪贴板历史" }));
      await Promise.resolve();
    });

    expect(mockInvoke).toHaveBeenCalledWith("set_quick_input_history_enabled", {
      enabled: false,
    });
  });

  it("剪贴板历史读取失败时显示后端只读原因", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_history_limit") return Promise.resolve(5);
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_history_notice")
        return Promise.resolve("剪贴板历史文件读取失败（被占用），本次运行不会保存任何修改");
      if (command === "get_quick_input_snippets_enabled") return Promise.resolve(true);
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
      await Promise.resolve();
    });

    expect(await screen.findByText(/剪贴板历史文件读取失败/)).toBeInTheDocument();
  });

  // 后端在「清空历史」成功后会把文件删掉并解除只读；提示必须跟着消失，
  // 否则用户已经处理好占用问题，界面还一直说「本次运行不会保存」。
  it("清空历史后只读提示随后端状态一起消失", async () => {
    let cleared = false;
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_history_limit") return Promise.resolve(5);
      if (command === "get_quick_input_history")
        return Promise.resolve(cleared ? [] : [{ preview: "secret", text: "secret" }]);
      if (command === "get_quick_input_history_notice")
        return Promise.resolve(
          cleared ? null : "剪贴板历史文件读取失败（被占用），本次运行不会保存任何修改",
        );
      if (command === "clear_quick_input_history") {
        cleared = true;
        return Promise.resolve();
      }
      if (command === "get_quick_input_snippets_enabled") return Promise.resolve(true);
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
      await Promise.resolve();
    });
    expect(await screen.findByText(/剪贴板历史文件读取失败/)).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "清空历史" }));
      await Promise.resolve();
    });
    await waitFor(() => expect(screen.queryByText(/剪贴板历史文件读取失败/)).toBeNull());
    expect(mockInvoke).toHaveBeenCalledWith("clear_quick_input_history");
  });

  // 文件被占用导致后端删除失败时必须提示失败，不能显示「已清空」。
  it("清空历史失败时提示错误且不显示已清空", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_history_limit") return Promise.resolve(5);
      if (command === "get_quick_input_history")
        return Promise.resolve([{ preview: "secret", text: "secret" }]);
      if (command === "get_quick_input_history_notice") return Promise.resolve(null);
      if (command === "clear_quick_input_history")
        return Promise.reject(new Error("删除剪贴板历史文件失败: 被占用"));
      if (command === "get_quick_input_snippets_enabled") return Promise.resolve(true);
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "清空历史" }));
      await Promise.resolve();
    });
    expect(await screen.findByText("清空失败")).toBeInTheDocument();
    expect(screen.queryByText("已清空")).toBeNull();
    expect(screen.getByText("secret")).toBeInTheDocument();
  });

  it("拖拽整行调整预设词顺序并保存", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_history_limit") return Promise.resolve(5);
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_snippets_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_snippets")
        return Promise.resolve(
          JSON.stringify([
            { label: "第一条", text: "first" },
            { label: "第二条", text: "second" },
          ]),
        );
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
    await act(async () => {
      await Promise.resolve();
    });

    const rows = document.querySelectorAll(".qi-snippet-row");
    expect(rows).toHaveLength(2);
    expect(rows[0]).toHaveTextContent("第一条");
    expect(rows[1]).toHaveTextContent("第二条");

    await act(async () => {
      // 把「第一条」拖到「第二条」行后半区，应插入到其后
      dispatchDrag(rows[0], "dragstart", 0);
      dispatchDrag(rows[1], "dragover", 100);
      dispatchDrag(rows[0], "dragend", 0);
      await Promise.resolve();
    });

    const reordered = document.querySelectorAll(".qi-snippet-row");
    expect(reordered[0]).toHaveTextContent("第二条");
    expect(reordered[1]).toHaveTextContent("第一条");
    expect(mockInvoke).toHaveBeenCalledWith("set_quick_input_snippets", {
      snippets: JSON.stringify([
        { label: "第二条", text: "second" },
        { label: "第一条", text: "first" },
      ]),
    });
  });

  it("拖到行上半区时插入到该行之前；未移动时不落库", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_history_limit") return Promise.resolve(5);
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_snippets_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_snippets")
        return Promise.resolve(
          JSON.stringify([
            { label: "第一条", text: "first" },
            { label: "第二条", text: "second" },
          ]),
        );
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
    await act(async () => {
      await Promise.resolve();
    });

    // 按下即松开（无 dragover）：不应调用保存
    const row = document.querySelectorAll(".qi-snippet-row")[0];
    await act(async () => {
      dispatchDrag(row, "dragstart", 0);
      dispatchDrag(row, "dragend", 0);
      await Promise.resolve();
    });
    expect(mockInvoke).not.toHaveBeenCalledWith("set_quick_input_snippets", expect.anything());

    // 把「第二条」拖到「第一条」行上半区，应插入到其前
    const firstRow = document.querySelectorAll(".qi-snippet-row")[0];
    const secondRow = document.querySelectorAll(".qi-snippet-row")[1];
    await act(async () => {
      dispatchDrag(secondRow, "dragstart", 0);
      dispatchDrag(firstRow, "dragover", -100);
      dispatchDrag(secondRow, "dragend", 0);
      await Promise.resolve();
    });

    const reordered = document.querySelectorAll(".qi-snippet-row");
    expect(reordered[0]).toHaveTextContent("第二条");
    expect(reordered[1]).toHaveTextContent("第一条");
    expect(mockInvoke).toHaveBeenCalledWith("set_quick_input_snippets", {
      snippets: JSON.stringify([
        { label: "第二条", text: "second" },
        { label: "第一条", text: "first" },
      ]),
    });
  });

  it("预设词保存失败时回滚列表并保留未提交的输入", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_history_limit") return Promise.resolve(5);
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_snippets_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_snippets")
        return Promise.resolve(JSON.stringify([{ label: "第一条", text: "first" }]));
      if (command === "set_quick_input_snippets")
        return Promise.reject(new Error("write failed"));
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
    await act(async () => {
      await Promise.resolve();
    });

    const textInput = screen.getByPlaceholderText("输入文本…");
    fireEvent.change(textInput, { target: { value: "新增内容" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "添加" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    // 界面回滚到保存前的列表，并提示失败
    const rows = document.querySelectorAll(".qi-snippet-row");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toHaveTextContent("第一条");
    expect(screen.getByText("保存失败")).toBeInTheDocument();
    // 输入内容保留，便于用户重试
    expect(textInput).toHaveValue("新增内容");
  });

  it("预设词保存失败回滚后，编辑行仍指向原来那条预设词", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_history_limit") return Promise.resolve(5);
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_snippets_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_snippets")
        return Promise.resolve(
          JSON.stringify([
            { label: "第一条", text: "first" },
            { label: "第二条", text: "second" },
          ]),
        );
      if (command === "set_quick_input_snippets")
        return Promise.reject(new Error("write failed"));
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
    await act(async () => {
      await Promise.resolve();
    });

    // 编辑第二条，随后删除第一条：编辑索引会乐观前移，回滚后必须仍指向第二条
    await act(async () => {
      fireEvent.click(screen.getAllByRole("button", { name: "编辑" })[1]);
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(screen.getAllByRole("button", { name: "删除" })[0]);
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(document.querySelectorAll(".qi-snippet-row")).toHaveLength(2);
    // 编辑行必须仍位于第二条的位置；仅比对输入框内容无法发现索引指错行
    const rows = Array.from(document.querySelectorAll(".qi-snippet-row"));
    expect(rows[1].classList.contains("qi-snippet-editing")).toBe(true);
    expect(rows[0]).toHaveTextContent("第一条");
    expect(rows[1].querySelectorAll("input")[1]).toHaveValue("second");
  });

  it("点击全部恢复按钮时逐个恢复所有悬浮窗", async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "全部恢复默认位置" }));
      await Promise.resolve();
    });

    expect(mockInvoke).toHaveBeenCalledWith("reset_window_position", { id: "orb" });
    expect(mockInvoke).toHaveBeenCalledWith("reset_window_position", { id: "monitor-overlay" });
    expect(mockInvoke).toHaveBeenCalledWith("reset_window_position", { id: "time-overlay" });
    expect(mockInvoke).toHaveBeenCalledWith("reset_window_position", { id: "todo-overlay" });
    expect(mockInvoke).toHaveBeenCalledWith("reset_window_position", {
      id: "system-cleaner-overlay",
    });
    expect(mockInvoke).toHaveBeenCalledWith("reset_window_position", {
      id: "sticky-notes-manager",
    });
  });

  it("恢复失败时按钮显示失败反馈", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "reset_window_position") {
        return Promise.reject(new Error("reset failed"));
      }
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    const resetButtons = screen.getAllByRole("button", { name: "恢复默认位置" });
    await act(async () => {
      fireEvent.click(resetButtons[0]);
      await Promise.resolve();
    });

    expect(screen.getByText("恢复失败")).toBeInTheDocument();
  });

  it("加载并保存贴图边框颜色和粗细", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_pin_border_color") return Promise.resolve("#12abEF");
      if (command === "get_pin_border_width") return Promise.resolve(4);
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    // 配置按页签懒加载：进入截图页后等待该页配置读取完成
    fireEvent.click(screen.getByRole("button", { name: "截图/录屏" }));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const color = screen.getByLabelText("贴图边框颜色") as HTMLInputElement;
    const width = screen.getByRole("combobox", { name: "贴图边框粗细" }) as HTMLSelectElement;
    expect(color.value).toBe("#12abef");
    expect(width.value).toBe("4");

    await act(async () => {
      fireEvent.change(color, { target: { value: "#abcdef" } });
      await Promise.resolve();
    });
    expect(mockInvoke).toHaveBeenCalledWith("set_pin_border_color", { color: "#ABCDEF" });

    await act(async () => {
      fireEvent.change(width, { target: { value: "2" } });
      await Promise.resolve();
    });
    expect(mockInvoke).toHaveBeenCalledWith("set_pin_border_width", { width: 2 });
  });

  it("does not let a late initial read overwrite a border edit", async () => {
    let resolveColor!: (value: string) => void;
    const colorRead = new Promise<string>((resolve) => {
      resolveColor = resolve;
    });
    mockInvoke.mockImplementation((command) => {
      if (command === "get_pin_border_color") return colorRead;
      if (command === "get_pin_border_width") return Promise.resolve(1);
      return Promise.resolve("");
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "截图/录屏" }));

    const color = screen.getByLabelText("贴图边框颜色") as HTMLInputElement;
    await act(async () => {
      fireEvent.change(color, { target: { value: "#abcdef" } });
      await Promise.resolve();
    });

    await act(async () => {
      resolveColor("#123456");
      await colorRead;
    });

    expect(color.value).toBe("#abcdef");
    expect(mockInvoke).toHaveBeenCalledWith("set_pin_border_color", { color: "#ABCDEF" });
  });

  it("rolls back to the loaded value when an early border save fails", async () => {
    let resolveColor!: (value: string) => void;
    const colorRead = new Promise<string>((resolve) => {
      resolveColor = resolve;
    });
    let rejectSave!: (reason?: unknown) => void;
    const colorSave = new Promise<void>((_, reject) => {
      rejectSave = reject;
    });
    mockInvoke.mockImplementation((command) => {
      if (command === "get_pin_border_color") return colorRead;
      if (command === "get_pin_border_width") return Promise.resolve(1);
      if (command === "set_pin_border_color") return colorSave;
      return Promise.resolve("");
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "截图/录屏" }));
    const color = screen.getByLabelText("贴图边框颜色") as HTMLInputElement;
    fireEvent.change(color, { target: { value: "#abcdef" } });

    await act(async () => {
      rejectSave(new Error("save failed"));
      await Promise.resolve();
    });
    expect(color.value).toBe("#abcdef");

    await act(async () => {
      resolveColor("#123456");
      await colorRead;
    });
    expect(color.value).toBe("#123456");
  });

  it("主题下拉框提供浅色、深色与跟随系统选项", async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    const select = screen.getByLabelText("主题") as HTMLSelectElement;
    expect(select).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "浅色" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "深色" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "跟随系统" })).toBeInTheDocument();

    await act(async () => {
      fireEvent.change(select, { target: { value: "system" } });
    });
    expect(select).toHaveValue("system");
  });
});

describe("Settings 窗口重新聚焦时同步工具启停状态", () => {
  it("悬浮球面板禁用系统监控后，重新聚焦设置页使「启动时自动打开」勾选框随之后置为禁用", async () => {
    let systemMonitorEnabled = true;
    mockInvoke.mockImplementation((command) => {
      switch (command) {
        case "get_system_monitor_enabled":
          return Promise.resolve(systemMonitorEnabled);
        case "get_todo_enabled":
          return Promise.resolve(true);
        case "get_timer_enabled":
          return Promise.resolve(true);
        case "get_tools_autostart":
          return Promise.resolve(["system-monitor"]);
        default:
          return Promise.resolve("");
      }
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "系统监控" }));
    await act(async () => {
      await Promise.resolve();
    });

    const checkbox = () =>
      screen.getByRole("checkbox", {
        name: "启动时自动打开",
      }) as HTMLInputElement;
    // 挂载快照为“已启用 + 已在自动打开列表” → 勾选框可用且勾选
    expect(checkbox()).toBeEnabled();
    expect(checkbox()).toBeChecked();

    // 模拟在悬浮球面板中禁用该系统监控工具
    systemMonitorEnabled = false;
    await act(async () => {
      emitMockFocus(false);
      emitMockFocus(true);
      await Promise.resolve();
      await Promise.resolve();
    });

    // 重新聚焦后应读取到最新启停状态：勾选框被禁用并提示先启用工具
    expect(checkbox()).toBeDisabled();
    expect(checkbox()).toBeChecked();
    expect(screen.getByText("该工具未启用，需先在悬浮球面板中启用")).toBeInTheDocument();
  });
});

describe("Settings 文字工具栏按钮顺序", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
  });

  const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

  it("按默认顺序渲染功能行；禁用/启用与拖拽排序均持久化", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_toolbar_features") return Promise.resolve([...DEFAULT_FEATURE_IDS]);
      if (command === "get_toolbar_feature_order") {
        return Promise.resolve([...DEFAULT_FEATURE_ORDER]);
      }
      if (command === "tts_get_voices") return Promise.resolve([]);
      return Promise.resolve("");
    });

    render(<Settings />);
    await act(async () => {
      await flush();
    });

    fireEvent.click(screen.getByRole("button", { name: "文字工具栏" }));
    await act(async () => {
      await flush();
    });

    const rows = document.querySelectorAll(".toolbar-order-row");
    expect(rows).toHaveLength(DEFAULT_FEATURE_ORDER.length);
    expect(rows[0]).toHaveTextContent("复制");
    expect(rows[1]).toHaveTextContent("搜索");

    // 关掉「复制」：调用 set_toolbar_features 持久化，行保留但开关置灰
    await act(async () => {
      fireEvent.click(screen.getByRole("switch", { name: "禁用复制" }));
      await flush();
    });
    expect(mockInvoke).toHaveBeenCalledWith("set_toolbar_features", {
      features: expect.not.arrayContaining(["copy"]),
    });

    // 拖拽将「复制」移到「搜索」之后：调用 set_toolbar_feature_order 持久化新顺序
    await act(async () => {
      const firstRow = document.querySelectorAll(".toolbar-order-row")[0];
      const secondRow = document.querySelectorAll(".toolbar-order-row")[1];
      dispatchDrag(firstRow, "dragstart", 0);
      dispatchDrag(secondRow, "dragover", 100);
      dispatchDrag(firstRow, "dragend", 0);
      await flush();
    });

    const orderCalls = mockInvoke.mock.calls.filter(([cmd]) => cmd === "set_toolbar_feature_order");
    expect(orderCalls).toHaveLength(1);
    const savedOrder = orderCalls[0][1] as { order: string[] };
    expect(savedOrder.order[0]).toBe("search");
    expect(savedOrder.order[1]).toBe("copy");
  });
});

describe("Settings 快速输入剪贴板历史管理", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
  });

  /** 提供一条收藏 + 一条普通历史记录的后端响应 */
  const mockHistoryData = (
    history: Array<{ preview: string; text: string; favorite?: boolean }>,
  ) => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history") return Promise.resolve(history);
      if (command === "get_quick_input_history_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_history_limit") return Promise.resolve(5);
      if (command === "get_quick_input_snippets_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_snippets") return Promise.resolve("");
      return Promise.resolve("");
    });
  };

  const openQuickInputTab = async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  };

  it("渲染收藏星标与单条删除操作，点击收藏调用后端并切换状态", async () => {
    mockHistoryData([
      { preview: "固定片段", text: "pinned", favorite: true },
      { preview: "普通片段", text: "normal", favorite: false },
    ]);
    await openQuickInputTab();

    const rows = document.querySelectorAll(".qi-history-row");
    expect(rows).toHaveLength(2);
    expect(screen.getByRole("button", { name: "取消收藏" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "收藏" })).toBeInTheDocument();

    // 收藏普通片段
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "收藏" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(mockInvoke).toHaveBeenCalledWith("set_quick_input_history_favorite", {
      text: "normal",
      favorite: true,
    });
    // 后端返回后应重新拉取列表（即使 mock 返回相同数据，也证明走了刷新路径）
    expect(mockInvoke).toHaveBeenCalledWith("get_quick_input_history");

    // 取消收藏固定片段
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "取消收藏" }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(mockInvoke).toHaveBeenCalledWith("set_quick_input_history_favorite", {
      text: "pinned",
      favorite: false,
    });
  });

  it("点击单条删除按钮时按文本调用后端", async () => {
    mockHistoryData([
      { preview: "敏感记录", text: "secret", favorite: false },
      { preview: "普通记录", text: "normal", favorite: false },
    ]);
    await openQuickInputTab();

    const secretRow = Array.from(document.querySelectorAll(".qi-history-row")).find((row) =>
      row.textContent?.includes("敏感记录"),
    ) as HTMLElement;
    const deleteButton = secretRow.querySelector('button[aria-label="删除"]') as HTMLButtonElement;
    expect(deleteButton).toBeTruthy();

    await act(async () => {
      fireEvent.click(deleteButton);
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(mockInvoke).toHaveBeenCalledWith("remove_quick_input_history_item", {
      text: "secret",
    });
  });
});

describe("Settings 快速输入音效反馈", () => {
  const openQuickInputTab = async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "快速输入" }));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  };

  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_sound_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_sound_style") return Promise.resolve("standard");
      if (command === "get_quick_input_sound_volume") return Promise.resolve(45);
      return Promise.resolve("");
    });
  });

  it("渲染开关与三档参数，默认从后端读取", async () => {
    await openQuickInputTab();
    expect(screen.getByRole("switch", { name: "音效反馈" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    // 风格下拉只有 minimal / standard 两档（none 不对外暴露）
    const style = screen.getByLabelText("音效风格") as HTMLSelectElement;
    expect(Array.from(style.options).map((o) => o.value)).toEqual(["standard", "minimal"]);
    expect(style.value).toBe("standard");
    expect((screen.getByLabelText("音量") as HTMLInputElement).value).toBe("45");
  });

  it("关闭音效时参数控件随之禁用", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_sound_enabled") return Promise.resolve(false);
      if (command === "get_quick_input_sound_style") return Promise.resolve("standard");
      if (command === "get_quick_input_sound_volume") return Promise.resolve(45);
      return Promise.resolve("");
    });
    await openQuickInputTab();
    expect(screen.getByLabelText("音效风格")).toBeDisabled();
    expect(screen.getByLabelText("音量")).toBeDisabled();
    // 试听按钮也应禁用（关闭状态下不该能试听）
    expect(screen.getByRole("button", { name: /试听「唤出」/ })).toBeDisabled();
  });

  it("切换开关时保存启用状态", async () => {
    await openQuickInputTab();
    const toggle = screen.getByRole("switch", { name: "音效反馈" });
    await act(async () => {
      fireEvent.click(toggle);
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(mockInvoke).toHaveBeenCalledWith("set_quick_input_sound_enabled", { enabled: false });
    expect(toggle).toHaveAttribute("aria-checked", "false");
  });

  it("切换风格时保存并试听该风格的样本音", async () => {
    await openQuickInputTab();
    await act(async () => {
      fireEvent.change(screen.getByLabelText("音效风格"), { target: { value: "minimal" } });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(mockInvoke).toHaveBeenCalledWith("set_quick_input_sound_style", { style: "minimal" });
    // 极简风格没有刻度音，用「确认」当样本
    expect(mockInvoke).toHaveBeenCalledWith("preview_quick_input_sound", { cue: "confirm" });
  });

  it("拖动音量时保存并夹取到 0-100", async () => {
    await openQuickInputTab();
    await act(async () => {
      fireEvent.change(screen.getByLabelText("音量"), { target: { value: "70" } });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(mockInvoke).toHaveBeenCalledWith("set_quick_input_sound_volume", { volume: 70 });
  });

  it("音量拖到 0 时不再试听（否则用户按了没反应会以为试听坏了）", async () => {
    await openQuickInputTab();
    const volume = screen.getByLabelText("音量");
    await act(async () => {
      fireEvent.change(volume, { target: { value: "0" } });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    mockInvoke.mockClear();
    await act(async () => {
      fireEvent.mouseUp(volume);
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(mockInvoke).not.toHaveBeenCalledWith("preview_quick_input_sound", {
      cue: "confirm",
    });
  });

  it("极简风格下禁用「划过」试听按钮", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_sound_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_sound_style") return Promise.resolve("minimal");
      if (command === "get_quick_input_sound_volume") return Promise.resolve(45);
      return Promise.resolve("");
    });
    await openQuickInputTab();
    expect(screen.getByRole("button", { name: /试听「划过」/ })).toBeDisabled();
    expect(screen.getByRole("button", { name: /试听「确认」/ })).not.toBeDisabled();
  });

  it("迟到的初始读取不得覆盖用户刚改的风格", async () => {
    let resolveStyle!: (value: string) => void;
    const styleRead = new Promise<string>((resolve) => {
      resolveStyle = resolve;
    });
    mockInvoke.mockImplementation((command) => {
      if (command === "get_quick_input_history") return Promise.resolve([]);
      if (command === "get_quick_input_sound_enabled") return Promise.resolve(true);
      if (command === "get_quick_input_sound_style") return styleRead;
      if (command === "get_quick_input_sound_volume") return Promise.resolve(45);
      return Promise.resolve("");
    });
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "快速输入" }));

    const style = screen.getByLabelText("音效风格") as HTMLSelectElement;
    await act(async () => {
      fireEvent.change(style, { target: { value: "minimal" } });
      await Promise.resolve();
    });
    await act(async () => {
      resolveStyle("standard");
      await styleRead;
    });
    expect(style.value).toBe("minimal");
  });
});

describe("Settings 时间工具页签（番茄钟已并入）", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
    mockInvoke.mockImplementation((command) => {
      switch (command) {
        case "get_pomodoro_config":
          return Promise.resolve(
            JSON.stringify({
              workMinutes: 45,
              shortBreakMinutes: 10,
              longBreakMinutes: 20,
              roundsBeforeLongBreak: 2,
              autoStartNext: true,
              notifySoundType: "tone",
            }),
          );
        // 真实契约是 Vec<String>；不写这一支会落到下面的 default 返回字符串，
        // 让「启动时自动打开」的快照同步拿到一个非数组（与后端行为不符）。
        case "get_tools_autostart":
          return Promise.resolve([]);
        default:
          return Promise.resolve("");
      }
    });
  });

  it("不再有独立的「番茄钟」页签，配置随「时间工具」页签一起载入", async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    // 独立页签必须消失，否则用户会在两处看到同一份番茄钟配置
    expect(screen.queryByRole("button", { name: "番茄钟" })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "时间工具" }));
    await act(async () => {
      await Promise.resolve();
    });

    // 番茄钟配置与时间工具自身的开关在同一页签，且取后端真值（非默认 25）
    await waitFor(() => expect(screen.getByLabelText("专注时长")).toHaveValue("45"));
    expect(screen.getByLabelText("短休息")).toHaveValue("10");
    expect(screen.getByLabelText("长休息")).toHaveValue("20");
    expect(screen.getByLabelText("长休息间隔")).toHaveValue("2");
    expect(screen.getByLabelText("到点自动开始下一阶段")).toBeChecked();
    expect(screen.getByLabelText("到点提醒")).toHaveValue("tone");
  });

  it("时间工具页签仍带自身的开关与「启动时自动打开」，且没有番茄钟的独立自启项", async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "时间工具" }));
    await act(async () => {
      await Promise.resolve();
    });

    expect(screen.getByLabelText("启用倒计时提醒")).toBeInTheDocument();
    expect(screen.getByLabelText("显示农历日期")).toBeInTheDocument();
    // 只保留一个「启动时自动打开」（归属时间工具整体），不再有番茄钟独立勾选框
    expect(screen.getAllByLabelText("启动时自动打开")).toHaveLength(1);
  });

  it("老配置里的 pomodoro 自启项会归一化成 timer（勾选态正确，且能被 UI 关掉）", async () => {
    mockInvoke.mockImplementation((command) => {
      switch (command) {
        case "get_system_monitor_enabled":
          return Promise.resolve(false);
        case "get_todo_enabled":
          return Promise.resolve(false);
        case "get_timer_enabled":
          return Promise.resolve(true);
        case "get_tools_autostart":
          // 升级前勾过「番茄钟」自启：后端存的是旧 ID，且 set_tools_autostart 不做迁移
          return Promise.resolve(["pomodoro"]);
        default:
          return Promise.resolve("");
      }
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "时间工具" }));
    await act(async () => {
      await Promise.resolve();
    });

    const checkbox = screen.getByRole("checkbox", {
      name: "启动时自动打开",
    }) as HTMLInputElement;
    // 不归一化时这里会是**未勾选**（勾选框只认 "timer"），而 FloatingOrb 又会把
    // "pomodoro" 别名成 "timer" 照常自动打开 —— 用户永远关不掉。
    expect(checkbox).toBeChecked();

    // 取消勾选后写回后端的数组里不应再残留 "pomodoro"（否则下次启动照旧打开）
    fireEvent.click(checkbox);
    await act(async () => {
      await Promise.resolve();
    });
    const saved = mockInvoke.mock.calls.filter(([c]) => c === "set_tools_autostart").pop();
    expect(saved?.[1]).toEqual({ ids: [] });
  });
});

describe("Settings 自启动勾选框的加载闸门", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
    mockInvoke.mockResolvedValue("");
  });

  it("自启列表读到之前勾选框不可点（否则全量写入会抹掉已有配置）", async () => {
    let resolveAutostart: ((value: string[]) => void) | undefined;
    mockInvoke.mockImplementation((command) => {
      if (command === "get_system_monitor_enabled") return Promise.resolve(true);
      if (command === "get_tools_autostart") {
        // 悬着不 resolve：模拟后端快照还没回来
        return new Promise<string[]>((resolve) => {
          resolveAutostart = resolve;
        });
      }
      return Promise.resolve("");
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "系统监控" }));
    await act(async () => {
      await Promise.resolve();
    });

    const checkbox = screen.getByRole("checkbox", { name: "启动时自动打开" });
    // autostartIds 初值是 []，而 set_tools_autostart 是全量覆盖语义：
    // 此时允许点击 ⇒ 一次点击就把原有的自启项（待办 / 时间工具）整份抹掉。
    expect(checkbox).toBeDisabled();
    expect(screen.getByText("正在读取配置…")).toBeInTheDocument();

    fireEvent.click(checkbox);
    await act(async () => {
      await Promise.resolve();
    });
    expect(mockInvoke).not.toHaveBeenCalledWith("set_tools_autostart", expect.anything());

    // 快照回来（这里模拟用户之前勾过「待办」）之后才允许改
    await act(async () => {
      resolveAutostart?.(["todo"]);
      await Promise.resolve();
    });
    expect(checkbox).not.toBeDisabled();
    expect(screen.queryByText("正在读取配置…")).toBeNull();
  });
});

describe("Settings 系统监控配置必须跟随浮窗改动", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
    mockInvoke.mockResolvedValue("");
  });

  const lastSavedMonitorConfig = () =>
    JSON.parse(
      String(
        (
          mockInvoke.mock.calls
            .filter(([command]) => command === "set_system_monitor_config")
            .pop()?.[1] as { config: string } | undefined
        )?.config,
      ),
    );

  const mockStoredMonitorConfig = (stored: Record<string, unknown>) =>
    mockInvoke.mockImplementation((command) => {
      if (command === "get_system_monitor_enabled") return Promise.resolve(true);
      if (command === "get_tools_autostart") return Promise.resolve<string[]>([]);
      if (command === "get_system_monitor_config") return Promise.resolve(JSON.stringify(stored));
      return Promise.resolve("");
    });

  const openMonitorTab = async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    fireEvent.click(screen.getByRole("button", { name: "系统监控" }));
    await act(async () => {
      await Promise.resolve();
    });
  };

  it("浮窗里改了显示模式后，本窗口改刷新间隔不得把它写回旧值", async () => {
    mockStoredMonitorConfig({ intervalMs: 1000, displayMode: "full", layout: "e" });
    await openMonitorTab();

    // 用户在监控浮窗里点了标题栏切到「迷你」：该窗口会广播这条事件。
    // 本窗口若不订阅，就会一直抱着 displayMode="full" 的陈旧副本，
    // 之后改「刷新间隔」时整份回写，把用户的显示模式静默改回去。
    await act(async () => {
      emitMockEvent("levitaire-system-monitor-config-changed", {
        intervalMs: 1000,
        displayMode: "mini",
        layout: "e",
      });
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.change(screen.getByLabelText("刷新间隔"), { target: { value: "2000" } });
      await Promise.resolve();
    });

    expect(lastSavedMonitorConfig()).toEqual({
      intervalMs: 2000,
      displayMode: "mini",
      layout: "e",
    });
  });

  /**
   * 与上一条同类、但漏点更隐蔽：广播比较函数里漏掉 `layout` 时，"只在浮窗里换了样式"
   * 会被当成自己发出的回声而跳过，设置页于是抱着旧样式；随后任何一次改动都会把它整份
   * 写回去 —— 用户在浮窗里选的样式被静默改回。
   */
  it("浮窗里换了显示样式后，本窗口改刷新间隔不得把它写回旧样式", async () => {
    mockStoredMonitorConfig({ intervalMs: 1000, displayMode: "full", layout: "e" });
    await openMonitorTab();

    await act(async () => {
      emitMockEvent("levitaire-system-monitor-config-changed", {
        intervalMs: 1000,
        displayMode: "full",
        layout: "b",
      });
      await Promise.resolve();
    });

    // 设置页里的样式下拉也要跟着切到 b（否则显示的是旧样式，用户看不到真实值）
    expect((screen.getByLabelText("显示样式") as HTMLSelectElement).value).toBe("b");

    await act(async () => {
      fireEvent.change(screen.getByLabelText("刷新间隔"), { target: { value: "5000" } });
      await Promise.resolve();
    });

    expect(lastSavedMonitorConfig()).toEqual({
      intervalMs: 5000,
      displayMode: "full",
      layout: "b",
    });
  });

  it("设置页切换显示样式时把 layout 一起写进配置", async () => {
    mockStoredMonitorConfig({ intervalMs: 1000, displayMode: "full", layout: "e" });
    await openMonitorTab();

    await act(async () => {
      fireEvent.change(screen.getByLabelText("显示样式"), { target: { value: "d" } });
      await Promise.resolve();
    });

    expect(lastSavedMonitorConfig()).toEqual({
      intervalMs: 1000,
      displayMode: "full",
      layout: "d",
    });
  });

  it("迷你模式下显示样式下拉不可用（mini 形态固定）", async () => {
    mockStoredMonitorConfig({ intervalMs: 1000, displayMode: "mini", layout: "e" });
    await openMonitorTab();

    expect(screen.getByLabelText("显示样式")).toBeDisabled();
    expect(screen.getByText("迷你模式形态固定，切回标准后生效")).toBeInTheDocument();
  });
});

describe("Settings 审计日志清空确认", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
    mockInvoke.mockResolvedValue("");
  });

  /** 切到某个页签并等待懒加载的 invoke 落定 */
  async function openTab(label: string) {
    fireEvent.click(screen.getByRole("button", { name: label }));
    await act(async () => {
      await Promise.resolve();
    });
  }

  it("离开系统清理页签后撤销「确认清空？」，回来后必须重新点「我要清空…」", async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await openTab("系统清理");
    // 未确认时主按钮是禁用的「清空审计日志」，破坏性动作不能一步可达
    expect(screen.getByRole("button", { name: "清空审计日志" })).toBeDisabled();

    fireEvent.click(screen.getByRole("button", { name: "我要清空…" }));
    expect(screen.getByRole("button", { name: "确认清空？" })).toBeEnabled();

    // 切走再回来：确认状态必须已经复位，否则第二下确认等于被跳过
    await openTab("系统监控");
    await openTab("系统清理");

    expect(screen.queryByRole("button", { name: "确认清空？" })).toBeNull();
    expect(screen.getByRole("button", { name: "清空审计日志" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "我要清空…" })).toBeInTheDocument();
    // 全程不应真的调用清空动作
    expect(mockInvoke).not.toHaveBeenCalledWith("disk_cleanup_audit_clear");
  });

  it("清空失败后也复位确认状态，不会留下可再点一次的「确认清空？」", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "disk_cleanup_audit_clear") return Promise.reject("磁盘只读");
      return Promise.resolve("");
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await openTab("系统清理");
    fireEvent.click(screen.getByRole("button", { name: "我要清空…" }));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "确认清空？" }));
      await Promise.resolve();
    });

    expect(mockInvoke).toHaveBeenCalledWith("disk_cleanup_audit_clear");
    expect(screen.getByRole("button", { name: "清空审计日志" })).toBeDisabled();
  });
});

describe("Settings 看门狗状态跟随后台检查结果", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
    mockInvoke.mockResolvedValue("");
  });

  /** 后端 `WatchStatus` 的最小快照（字段为 camelCase） */
  function watchStatus(patch: Partial<Record<string, unknown>> = {}) {
    return {
      enabled: true,
      intervalHours: 24,
      minBytes: 1024,
      minDeltaBytes: 1024,
      minAgeDays: 7,
      targets: ["C:\\"],
      lastRunAt: null as string | null,
      lastError: null as string | null,
      current: null,
      dirsVisited: 0,
      alerts: [] as unknown[],
      ...patch,
    };
  }

  async function openTab(label: string) {
    fireEvent.click(screen.getByRole("button", { name: label }));
    await act(async () => {
      await Promise.resolve();
    });
  }

  it("后台检查推来的事件会刷新「上次检查」与告警条数", async () => {
    mockInvoke.mockImplementation((command) => {
      if (command === "disk_cleanup_watch_status")
        return Promise.resolve(watchStatus({ lastRunAt: "2026-10-01T09:00:00+08:00" }));
      return Promise.resolve("");
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    await openTab("系统清理");

    expect(screen.getByText("上次检查：2026-10-01T09:00:00+08:00")).toBeInTheDocument();
    expect(screen.queryByText(/条失控告警/)).toBeNull();

    // 后台周期检查跑完，后端推一条全量快照
    await act(async () => {
      emitMockEvent(
        "disk-cleanup-watchdog",
        watchStatus({
          lastRunAt: "2026-10-28T09:00:00+08:00",
          alerts: [{ path: "C:\Temp", bytes: 4096, deltaBytes: 2048, deltaDays: 3 }],
        }),
      );
      await Promise.resolve();
    });

    expect(screen.getByText("上次检查：2026-10-28T09:00:00+08:00")).toBeInTheDocument();
    expect(screen.getByText(/当前有 1 条失控告警/)).toBeInTheDocument();
  });

  it("切走再回到系统清理页时会重读看门狗状态", async () => {
    let reads = 0;
    mockInvoke.mockImplementation((command) => {
      if (command === "disk_cleanup_watch_status") {
        reads += 1;
        return Promise.resolve(
          watchStatus({ lastRunAt: `2026-10-0${reads}T09:00:00+08:00` }),
        );
      }
      return Promise.resolve("");
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    await openTab("系统清理");
    expect(screen.getByText("上次检查：2026-10-01T09:00:00+08:00")).toBeInTheDocument();

    // 页面开着的时候后台又跑了一轮，切走再回来必须读到新的时间
    await openTab("系统监控");
    await openTab("系统清理");

    expect(reads).toBe(2);
    expect(screen.getByText("上次检查：2026-10-02T09:00:00+08:00")).toBeInTheDocument();
  });

  it("窗口重新聚焦时重读看门狗状态", async () => {
    let lastRunAt = "2026-10-01T09:00:00+08:00";
    mockInvoke.mockImplementation((command) => {
      if (command === "disk_cleanup_watch_status")
        return Promise.resolve(watchStatus({ lastRunAt }));
      return Promise.resolve("");
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    await openTab("系统清理");
    expect(screen.getByText("上次检查：2026-10-01T09:00:00+08:00")).toBeInTheDocument();

    lastRunAt = "2026-10-28T09:00:00+08:00";
    await act(async () => {
      emitMockFocus(false);
      emitMockFocus(true);
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByText("上次检查：2026-10-28T09:00:00+08:00")).toBeInTheDocument();
  });

  it("较晚返回的旧读取不会把后台事件的新结果盖回去", async () => {
    // 进入页签的那次读取先挂起、后台事件先到 —— 「谁后返回谁说了算」最容易在这里翻车
    let resolveRead: (status: unknown) => void = () => {};
    mockInvoke.mockImplementation((command) => {
      if (command === "disk_cleanup_watch_status")
        return new Promise((resolve) => {
          resolveRead = resolve;
        });
      return Promise.resolve("");
    });

    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });
    await openTab("系统清理");

    await act(async () => {
      emitMockEvent(
        "disk-cleanup-watchdog",
        watchStatus({ lastRunAt: "2026-10-28T09:00:00+08:00" }),
      );
      await Promise.resolve();
    });
    expect(screen.getByText("上次检查：2026-10-28T09:00:00+08:00")).toBeInTheDocument();

    // 挂起的那次读取现在才返回，手里是更早的快照：不能再覆盖已显示的新结果
    await act(async () => {
      resolveRead(watchStatus({ lastRunAt: "2026-10-01T09:00:00+08:00" }));
      await Promise.resolve();
    });
    expect(screen.getByText("上次检查：2026-10-28T09:00:00+08:00")).toBeInTheDocument();
    expect(screen.queryByText("上次检查：2026-10-01T09:00:00+08:00")).toBeNull();
  });
});

describe("Settings 在线更新", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    clearMockListeners();
    localStorage.clear();
    mockInvoke.mockImplementation((command: string) => {
      if (command === "get_update_status" || command === "check_for_updates") {
        return Promise.resolve({
          version: null,
          notes: "",
          phase: "idle",
          received: 0,
          total: null,
          error: null,
        });
      }
      return Promise.resolve("");
    });
  });

  it("已是最新版本时仍保留再次检查入口", async () => {
    render(<Settings />);
    await act(async () => {
      await Promise.resolve();
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "检查更新" }));
      await Promise.resolve();
    });

    expect(screen.getByText("已是最新版本")).toBeInTheDocument();

    // 上一轮检查结束后按钮不能消失，否则本窗口里无法再发起一次检查
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "再次检查" }));
      await Promise.resolve();
    });

    expect(
      mockInvoke.mock.calls.filter(([command]) => command === "check_for_updates"),
    ).toHaveLength(2);
    expect(screen.getByText("已是最新版本")).toBeInTheDocument();
  });
});
