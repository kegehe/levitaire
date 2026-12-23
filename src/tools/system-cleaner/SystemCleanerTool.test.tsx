import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { emitMockEvent } from "../../test/tauri-mock";
import SystemCleanerTool from "./SystemCleanerTool";

/**
 * 面板的可测行为。
 *
 * 重点是**后端说了算**的那几件事：
 * - 空间账目分栏（「可立即释放」与「隔离区暂存」必须分开显示，§10.2）；
 * - 不可恢复项要经过一次确认，且确认是带着 `confirmedUnrecoverable: true`
 *   再往后端发一次的（后端会自己裁决，前端只负责把话转述给用户）。
 */

const mockInvoke = vi.mocked(invoke);

const RECYCLE_BIN_RULE = {
  id: "recycle-bin",
  name: "回收站",
  group: "system" as const,
  tier: "L1" as const,
  requiresAdmin: false,
  defaultChecked: false,
  consequence: "永久删除所有固定磁盘回收站内的全部内容，不可撤销。",
  undo: "none" as const,
  guard: [{ kind: "confirmUnrecoverable" }],
  strategy: { kind: "shellEmptyRecycleBin" },
};

const TEMP_RULE = {
  id: "temp-user",
  name: "用户临时文件",
  group: "cache" as const,
  tier: "L1" as const,
  requiresAdmin: false,
  defaultChecked: true,
  consequence: "只删除 7 天前、且当前未被占用的临时文件。",
  undo: "none" as const,
  guard: [],
  strategy: { kind: "purgeContents", olderThanDays: 7 },
};

/** 第三条规则：只在「确认期间改勾选」那条用例里用得上（充当"从没扫过"的那一项）。 */
const CACHE_RULE = {
  id: "browser-cache",
  name: "浏览器缓存",
  group: "cache" as const,
  tier: "L1" as const,
  requiresAdmin: false,
  defaultChecked: false,
  consequence: "删除各浏览器的缓存目录。",
  undo: "none" as const,
  guard: [],
  strategy: { kind: "purgeContents", olderThanDays: 0 },
};

const LEDGER = {
  immediateBytes: 3 * 1024 * 1024 * 1024,
  pendingQuarantineBytes: 0,
  quarantineBytes: 512 * 1024 * 1024,
  quarantineUserDataBytes: 64 * 1024 * 1024,
  needsConfirmBytes: 0,
};

type CommandStub = (args?: Record<string, unknown>) => unknown;

function stubCommands(overrides: Record<string, CommandStub> = {}) {
  // `invoke` 的入参类型是 `InvokeArgs`（可能是数组或二进制），比这里的桩宽。
  // 用 `never` 收口参数位，避免为这点测试代码引入对 InvokeArgs 的依赖。
  mockInvoke.mockImplementation((async (command: string, raw?: unknown) => {
    const args = (raw ?? undefined) as Record<string, unknown> | undefined;
    const override = overrides[command];
    if (override) return override(args);
    switch (command) {
      case "disk_cleanup_rules":
        return { rules: [TEMP_RULE, RECYCLE_BIN_RULE], rulesError: null };
      case "disk_cleanup_volumes":
        return [
          {
            mountPoint: "C:\\",
            totalBytes: 274_877_906_944,
            freeBytes: 39_400_000_000,
            isSystem: true,
          },
        ];
      case "get_system_cleaner_quarantine_days":
        return 7;
      case "disk_cleanup_quarantine_list":
        return [];
      case "disk_cleanup_quarantine_summary":
        return [512 * 1024 * 1024, 64 * 1024 * 1024];
      default:
        return null;
    }
  }) as never);
}

async function mount() {
  const view = render(<SystemCleanerTool />);
  // 挂载时那几条 invoke 是异步的，等它们落地
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
  return view;
}

/** 让后端推一份状态快照过来（进度走的是这条事件）。 */
async function pushStatus(payload: Record<string, unknown>) {
  await act(async () => {
    emitMockEvent("disk-cleanup-status", payload);
    await Promise.resolve();
  });
}

/** 让后端推一份占用发现快照过来。 */
async function pushDiscovery(payload: Record<string, unknown>) {
  await act(async () => {
    emitMockEvent("disk-cleanup-discovery", payload);
    await Promise.resolve();
  });
}

/** 展开一个高级分区折叠行（空间分析 / 隔离区 / 审计日志）。 */
async function openFold(name: RegExp) {
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name }));
    await Promise.resolve();
  });
}

const QUARANTINE_ENTRIES = [
  {
    id: "q-1",
    jobId: "job-1",
    seq: 1,
    originalPath: "C:\\Users\\me\\AppData\\Local\\OldData",
    size: 3 * 1024 ** 3,
    movedAt: "2026-11-20T10:00:00+08:00",
    source: "rule",
    isUserData: true,
    isDir: true,
    partial: false,
  },
  {
    id: "q-2",
    jobId: "job-1",
    seq: 2,
    originalPath: "C:\\Windows\\Temp\\Cache",
    size: 1024 ** 3,
    movedAt: "2026-11-20T10:00:00+08:00",
    source: "rule",
    isUserData: false,
    isDir: true,
    partial: false,
  },
];

/** 挂载并展开隔离区，等清单落地。 */
async function mountQuarantinePanel() {
  stubCommands({ disk_cleanup_quarantine_list: () => QUARANTINE_ENTRIES });
  await mount();
  await act(async () => {
    for (let i = 0; i < 4; i += 1) await Promise.resolve();
  });
  await openFold(/隔离区/);
  await screen.findByText("C:\\Users\\me\\AppData\\Local\\OldData");
}

/** 已发出的隔离区永久删除命令（单条与全部都算）。 */
function purgeCommandCalls() {
  return mockInvoke.mock.calls.filter(
    ([command]) =>
      command === "disk_cleanup_quarantine_purge" ||
      command === "disk_cleanup_quarantine_purge_all",
  );
}

/** 已发出的「放入隔离区」命令（按命令名过滤，避免把「没被调用」写成参数不匹配）。 */
function quarantineCommandCalls() {
  return mockInvoke.mock.calls.filter(
    ([command]) => command === "disk_cleanup_quarantine_discovery",
  );
}

/** 推一份「扫描完成（ready）」的状态快照：只有报告列表是变化的。 */
async function pushReports(reports: Array<Record<string, unknown>>) {
  await pushStatus({
    jobId: "1",
    phase: "ready",
    dryRun: true,
    currentRule: null,
    progress: null,
    reports,
    totals: {},
    advice: [],
    ledger: LEDGER,
    discoveries: [],
    error: null,
    rulesError: null,
  });
}

/** 构造一条规则报告：组件只读其中几个字段，其余给零值。 */
function ruleReport(ruleId: string, overrides: Record<string, unknown> = {}) {
  return {
    ruleId,
    ruleName: "",
    tier: "L1",
    status: "ok",
    targetDisplay: "C:\\Users\\me\\AppData\\Local\\Temp",
    files: 0,
    dirs: 0,
    bytesDeleted: 0,
    quarantined: 0,
    bytesQuarantined: 0,
    skippedInUse: 0,
    skippedTooRecent: 0,
    readonlySkipped: 0,
    reparseSkipped: 0,
    vanished: 0,
    bytesVanished: 0,
    failures: 0,
    samplePaths: [],
    error: null,
    ...overrides,
  };
}

/** 某条规则行的根节点（用勾选框反查，避免依赖行内的中文文案）。 */
function ruleRow(name: RegExp): Element {
  const row = screen.getByRole("checkbox", { name }).closest(".cleaner-rule");
  if (!row) throw new Error(`没找到规则行：${name}`);
  return row;
}

/** 某条规则行右侧的体积文字。 */
function ruleSize(name: RegExp): string {
  const cell = ruleRow(name).querySelector(".cleaner-rule-size");
  if (!cell) throw new Error(`这一行没有体积列：${name}`);
  return cell.textContent ?? "";
}

/** 展开某条规则的详情（点那一行的 ⓘ）。 */
async function toggleRuleDetail(name: RegExp) {
  const info = ruleRow(name).querySelector(".cleaner-info");
  if (!info) throw new Error(`这一行没有详情入口：${name}`);
  await act(async () => {
    fireEvent.click(info);
    await Promise.resolve();
  });
}

beforeEach(() => {
  vi.clearAllMocks();
  stubCommands();
});

describe("SystemCleanerTool", () => {
  it("渲染清理项，并且默认只勾选安全项（回收站不默认勾选）", async () => {
    await mount();
    await pushStatus({
      jobId: "1",
      phase: "ready",
      dryRun: true,
      currentRule: null,
      progress: null,
      reports: [],
      totals: {},
      advice: [],
      ledger: LEDGER,
      discoveries: [],
      error: null,
      rulesError: null,
    });

    expect(screen.getByText("系统清理")).toBeInTheDocument();
    const temp = screen.getByRole("checkbox", { name: /用户临时文件/ }) as HTMLInputElement;
    const recycle = screen.getByRole("checkbox", { name: /回收站/ }) as HTMLInputElement;
    expect(temp.checked).toBe(true);
    expect(recycle.checked).toBe(false);
    expect(screen.getByText("需确认")).toBeInTheDocument();
  });

  it("启动维护期间显示维护提示并暂停发起新操作", async () => {
    await mount();
    await pushStatus({
      jobId: null,
      phase: "idle",
      dryRun: false,
      currentRule: null,
      progress: null,
      reports: [],
      totals: {},
      advice: [],
      ledger: LEDGER,
      discoveries: [],
      error: null,
      rulesError: null,
      maintenance: true,
    });

    // 维护不改变 phase，但界面不能显示成空闲：否则用户点按钮会被后端拒绝
    expect(screen.getByText("正在整理隔离区，请稍候…")).toBeInTheDocument();
    // 维护没有可取消的任务，不能出现「取消」
    expect(screen.queryByRole("button", { name: "取消" })).toBeNull();
    // 常规的扫描 / 清理入口在维护期间不出现
    expect(screen.queryByRole("button", { name: "重新扫描" })).toBeNull();
    expect(screen.queryByRole("button", { name: "清理所选项目" })).toBeNull();
  });

  it("空间账目分栏：「可立即释放」与「隔离区暂存」分开显示", async () => {
    await mount();
    await pushStatus({
      jobId: "1",
      phase: "ready",
      dryRun: true,
      currentRule: null,
      progress: null,
      reports: [],
      totals: {},
      advice: [],
      ledger: LEDGER,
      discoveries: [],
      error: null,
      rulesError: null,
    });

    // 三格统计头：第一格（强调色）是可立即释放，第二格单独给隔离区
    expect(screen.getByText("可立即释放")).toBeInTheDocument();
    expect(screen.getByText("3.0 GB")).toBeInTheDocument();
    expect(screen.getByText("隔离区暂存")).toBeInTheDocument();
    expect(screen.getByText("512 MB")).toBeInTheDocument();
    // 账目细分（用户数据部分）不占主视图，收在「隔离区」折叠区里
    await openFold(/隔离区/);
    expect(screen.getByText(/其中属于用户数据，不会被自动删除/)).toBeInTheDocument();
    expect(screen.getByText(/64\.0 MB/)).toBeInTheDocument();
  });

  it("构成条与标题同源：取消勾选不会缩水，并汇总前 4 之外的项", async () => {
    await mount();
    const GB = 1024 * 1024 * 1024;
    await pushStatus({
      jobId: "1",
      phase: "ready",
      dryRun: true,
      currentRule: null,
      progress: null,
      reports: [
        ruleReport("temp-user", { ruleName: "用户临时文件", bytesDeleted: 10 * GB }),
        ruleReport("r-2", { ruleName: "第二项", bytesDeleted: 5 * GB }),
        ruleReport("r-3", { ruleName: "第三项", bytesDeleted: 4 * GB }),
        ruleReport("r-4", { ruleName: "第四项", bytesDeleted: 3 * GB }),
        ruleReport("recycle-bin", { ruleName: "回收站", bytesDeleted: 2 * GB }),
      ],
      totals: {},
      advice: [],
      ledger: { ...LEDGER, immediateBytes: 24 * GB },
      discoveries: [],
      error: null,
      rulesError: null,
    });

    // 取消勾选最大的 TEMP：headline 与构成条都描述「上一轮报告」，不应随之缩水。
    fireEvent.click(screen.getByRole("checkbox", { name: /用户临时文件/ }));

    expect(screen.getByText("24.0 GB")).toBeInTheDocument();
    const legend = document.querySelector(".cleaner-compose-legend");
    expect(legend?.textContent).toContain("用户临时文件");
    expect(legend?.textContent).toContain("其他 1 项");
    // 前 4 项 + 「其他 N 项」各一段
    expect(document.querySelectorAll(".cleaner-compose-bar i")).toHaveLength(5);
  });

  it("未扫描前不给执行清理", async () => {
    await mount();
    const start = screen.getByRole("button", { name: "清理所选项目" }) as HTMLButtonElement;
    expect(start.disabled).toBe(true);
    expect(start.title).toContain("请先扫描一次");
  });

  it("扫过 A 之后再勾上从没扫过的 B：清理按钮必须灭掉（否则 B 会被删且没预览过）", async () => {
    await mount();
    // 只扫了默认勾选的「用户临时文件」
    await pushReports([ruleReport("temp-user")]);
    const start = screen.getByRole("button", { name: "清理所选项目" }) as HTMLButtonElement;
    expect(start.disabled).toBe(false);

    // 再勾上回收站：它没有本轮报告，界面上从没展示过它会删掉哪些东西。
    // 判据必须是"勾选项都扫过"，只看"扫过一次"这里就会亮着。
    await act(async () => {
      fireEvent.click(screen.getByRole("checkbox", { name: /回收站/ }));
      await Promise.resolve();
    });
    expect(start.disabled).toBe(true);
    expect(start.title).toContain("回收站");
    // 原因还必须是**看得见**的文本：disabled 按钮的 title 在 WebView2 下弹不出来
    expect(screen.getByText(/还有 1 项未扫描/)).toBeInTheDocument();

    // 连它一起重扫之后才放行
    await pushReports([ruleReport("temp-user"), ruleReport("recycle-bin")]);
    expect(start.disabled).toBe(false);
  });

  it("确认期间勾选变了：确认作废（否则没扫过的项能借「确认执行」被删掉）", async () => {
    // 多一条规则：默认勾的临时文件、需确认的回收站、以及从没扫过的浏览器缓存
    stubCommands({
      disk_cleanup_rules: () => ({
        rules: [TEMP_RULE, RECYCLE_BIN_RULE, CACHE_RULE],
        rulesError: null,
      }),
      disk_cleanup_start: () => {
        throw new Error("以下清理项的内容不可恢复，需要你确认：回收站");
      },
    });
    await mount();
    await pushReports([ruleReport("temp-user"), ruleReport("recycle-bin")]);

    // 勾上回收站（两项都已扫过），点清理 → 后端要确认，确认弹窗出现
    await act(async () => {
      fireEvent.click(screen.getByRole("checkbox", { name: /回收站/ }));
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "清理所选项目" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByText("内容不可恢复")).toBeInTheDocument();

    // 再勾上从没扫描过的浏览器缓存：「确认执行」发的是**此刻**的勾选，
    // 所以确认必须跟着作废（这里直接改状态绕过模态遮罩），否则它会跟着一起被删。
    await act(async () => {
      fireEvent.click(screen.getByRole("checkbox", { name: /浏览器缓存/ }));
      await Promise.resolve();
    });
    expect(screen.queryByText("内容不可恢复")).not.toBeInTheDocument();
    const start = screen.getByRole("button", { name: "清理所选项目" }) as HTMLButtonElement;
    expect(start.disabled).toBe(true);
  });

  it("「全选」一次勾上全部清理项，「全不选」一次取消（按钮文案随状态翻面）", async () => {
    stubCommands({
      disk_cleanup_rules: () => ({
        rules: [TEMP_RULE, CACHE_RULE, RECYCLE_BIN_RULE],
        rulesError: null,
      }),
    });
    await mount();

    const box = (name: RegExp) => screen.getByRole("checkbox", { name }) as HTMLInputElement;
    // 初始只勾了默认安全项
    expect(box(/用户临时文件/).checked).toBe(true);
    expect(box(/浏览器缓存/).checked).toBe(false);
    expect(box(/回收站/).checked).toBe(false);
    expect(screen.getByText("1/3 项")).toBeInTheDocument();

    // 全选：含标着「需确认」的回收站，计数随之对得上（少勾一项会让 n/N 看着像坏了）
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "全选" }));
      await Promise.resolve();
    });
    expect(box(/用户临时文件/).checked).toBe(true);
    expect(box(/浏览器缓存/).checked).toBe(true);
    expect(box(/回收站/).checked).toBe(true);
    expect(screen.getByText("3/3 项")).toBeInTheDocument();
    // 已经全勾上，按钮翻成「全不选」
    expect(screen.queryByRole("button", { name: "全选" })).not.toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "全不选" }));
      await Promise.resolve();
    });
    expect(box(/用户临时文件/).checked).toBe(false);
    expect(box(/浏览器缓存/).checked).toBe(false);
    expect(box(/回收站/).checked).toBe(false);
    expect(screen.getByText("0/3 项")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "全选" })).toBeInTheDocument();
  });

  it("「全选」同样作废确认：它会把没扫过的项一起带上", async () => {
    stubCommands({
      disk_cleanup_rules: () => ({
        rules: [TEMP_RULE, RECYCLE_BIN_RULE, CACHE_RULE],
        rulesError: null,
      }),
      disk_cleanup_start: () => {
        throw new Error("以下清理项的内容不可恢复，需要你确认：回收站");
      },
    });
    await mount();
    await pushReports([ruleReport("temp-user"), ruleReport("recycle-bin")]);

    await act(async () => {
      fireEvent.click(screen.getByRole("checkbox", { name: /回收站/ }));
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "清理所选项目" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByText("内容不可恢复")).toBeInTheDocument();

    // 全选把从没扫描过的「浏览器缓存」也勾上了 —— 与单项勾选同一条纪律：
    // 确认必须作废，否则「确认执行」会连带删掉一个从没预览过的项。
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "全选" }));
      await Promise.resolve();
    });
    expect(screen.queryByText("内容不可恢复")).not.toBeInTheDocument();
    const start = screen.getByRole("button", { name: "清理所选项目" }) as HTMLButtonElement;
    expect(start.disabled).toBe(true);
    expect(screen.getByText(/还有 1 项未扫描/)).toBeInTheDocument();
  });

  it("有任务在跑时不给全选（勾选框自己也是禁用的）", async () => {
    await mount();
    await pushDiscovery({
      jobId: "9",
      phase: "scanning",
      volume: "C:\\",
      reportDepth: 4,
      dirsVisited: 1,
      current: null,
      unreadableDirs: 0,
      entries: [],
    });
    expect((screen.getByRole("button", { name: "全选" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("有任务在跑时不让人确认：按钮禁用并写明原因，而不是点完弹红字", async () => {
    stubCommands({
      disk_cleanup_start: () => {
        throw new Error("以下清理项的内容不可恢复，需要你确认：回收站");
      },
    });
    await mount();
    await pushReports([ruleReport("temp-user"), ruleReport("recycle-bin")]);
    await act(async () => {
      fireEvent.click(screen.getByRole("checkbox", { name: /回收站/ }));
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "清理所选项目" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    const confirm = screen.getByRole("button", { name: "确认执行" }) as HTMLButtonElement;
    expect(confirm.disabled).toBe(false);

    // 占用发现扫描开跑 —— 后端重入闸门这时会拒掉清理，界面要抢先把这条路封上
    await pushDiscovery({
      jobId: "9",
      phase: "scanning",
      volume: "C:\\",
      reportDepth: 4,
      dirsVisited: 1,
      current: null,
      unreadableDirs: 0,
      entries: [],
    });
    expect(confirm.disabled).toBe(true);
    expect(screen.getByText(/当前有任务在进行中/)).toBeInTheDocument();
    // 禁用原因也要进无障碍描述，否则读屏只知道"点不了"、不知道为什么
    const dialog = screen.getByRole("alertdialog", { name: "内容不可恢复" });
    expect(dialog).toHaveAccessibleDescription(/当前有任务在进行中/);
  });

  it("不可恢复项要确认一次，确认后才带 confirmedUnrecoverable 再发一次", async () => {
    await mount();

    // 扫描结果要盖住**随后会勾上的每一项**：清理按钮的可用条件是「勾选项都扫过」，
    // 这里默认勾着临时文件、下面再勾回收站，两份报告都得在。
    await pushReports([ruleReport("temp-user"), ruleReport("recycle-bin")]);

    // 勾上回收站
    fireEvent.click(screen.getByRole("checkbox", { name: /回收站/ }));

    // 后端把「需要确认」当成错误返回；只覆盖这一条命令，其余仍走默认桩
    const startCalls: Array<Record<string, unknown>> = [];
    stubCommands({
      disk_cleanup_start: (args) => {
        startCalls.push(args ?? {});
        if (!args?.confirmedUnrecoverable) {
          throw new Error("以下清理项的内容不可恢复，需要你确认：回收站");
        }
        return null;
      },
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "清理所选项目" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(startCalls).toHaveLength(1);
    expect(startCalls[0].confirmedUnrecoverable).toBe(false);

    // 出现确认弹窗，而不是红字报错
    expect(screen.getByText("内容不可恢复")).toBeInTheDocument();
    expect(screen.queryByText(/内容不可恢复，需要你确认/)).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "确认执行" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(startCalls).toHaveLength(2);
    expect(startCalls[1].confirmedUnrecoverable).toBe(true);
    // 确认弹窗收起
    expect(screen.queryByText("内容不可恢复")).not.toBeInTheDocument();
  });

  it("需要确认时用统一确认弹窗（遮罩层），而不是挂在滚动区末尾", async () => {
    // 面板内容通常超出窗口高度：内联在滚动区末尾的确认条会落在视野外，
    // 用户点完按钮看不到任何变化。确认必须走覆盖层，滚动位置不影响它是否可见。
    stubCommands({
      disk_cleanup_start: () => {
        throw new Error("以下清理项的内容不可恢复，需要你确认：回收站");
      },
    });
    await mount();
    await pushReports([ruleReport("temp-user"), ruleReport("recycle-bin")]);

    await act(async () => {
      fireEvent.click(screen.getByRole("checkbox", { name: /回收站/ }));
      await Promise.resolve();
    });
    const start = screen.getByRole("button", { name: "清理所选项目" });
    await act(async () => {
      fireEvent.click(start);
      await Promise.resolve();
      await Promise.resolve();
    });

    const dialog = screen.getByRole("alertdialog", { name: "内容不可恢复" });
    expect(dialog).toHaveAttribute("aria-modal", "true");
    // 不在滚动容器里 —— 否则仍可能被滚出视野
    expect(dialog.closest(".cleaner-scroll")).toBeNull();
    expect(dialog.closest(".confirm-dialog-veil")).not.toBeNull();
    expect(screen.getByRole("button", { name: "确认执行" })).toBeInTheDocument();
    // 后果说明要挂在弹窗上，读屏能听到；不能只有标题
    expect(dialog).toHaveAccessibleDescription(/不会被放进隔离区/);
  });

  it("用户数据目录放入隔离区同样走确认弹窗，确认后才带 confirmUserData 发请求", async () => {
    await mount();
    await pushDiscovery({
      jobId: "9",
      phase: "done",
      volume: "C:\\",
      reportDepth: 4,
      dirsVisited: 10,
      current: null,
      unreadableDirs: 0,
      entries: [
        {
          id: "d-000000000000003",
          path: "C:\\Users\\me\\AppData\\Local\\OldData",
          bytes: 2 * 1024 * 1024 * 1024,
          files: 300,
          deltaBytes: null,
          deltaDays: null,
          isUserData: true,
          newestMtime: 0,
        },
      ],
      baselineAt: null,
      baselineDays: null,
      lastSnapshotAt: null,
      error: null,
    });
    await openFold(/空间分析/);

    const trigger = screen.getByRole("button", { name: "放入隔离区" });
    // jsdom 的 fireEvent.click 不移动焦点；真浏览器里点击会把焦点给按钮
    trigger.focus();
    await act(async () => {
      fireEvent.click(trigger);
      await Promise.resolve();
    });

    const dialog = screen.getByRole("alertdialog", { name: "这是用户数据目录" });
    expect(dialog.closest(".cleaner-scroll")).toBeNull();
    expect(dialog.textContent).toContain("C:\\Users\\me\\AppData\\Local\\OldData");
    // 确认之前不发请求
    expect(quarantineCommandCalls()).toHaveLength(0);

    // 取消后焦点回到触发按钮，键盘用户不用从窗口开头重新 Tab
    await act(async () => {
      fireEvent.click(within(dialog).getByRole("button", { name: "取消" }));
      await Promise.resolve();
    });
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(document.activeElement).toBe(trigger);

    // 重新打开并确认：确认后才发出请求，且必须带 confirmUserData: true
    await act(async () => {
      fireEvent.click(trigger);
      await Promise.resolve();
    });
    const reopened = screen.getByRole("alertdialog", { name: "这是用户数据目录" });
    await act(async () => {
      fireEvent.click(within(reopened).getByRole("button", { name: "确认放入隔离区" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(quarantineCommandCalls()).toHaveLength(1);
    expect(quarantineCommandCalls()[0][1]).toEqual({
      discoveryId: "d-000000000000003",
      confirmUserData: true,
    });
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });

  it("前端判为非用户数据、后端仍拒绝时，补一次确认弹窗（后端是最终裁决）", async () => {
    stubCommands({
      disk_cleanup_quarantine_discovery: (args) => {
        if (!args?.confirmUserData) throw new Error("该目录落在用户数据目录之内，请确认");
        return null;
      },
    });
    await mount();
    await pushDiscovery({
      jobId: "9",
      phase: "done",
      volume: "C:\\",
      reportDepth: 4,
      dirsVisited: 10,
      current: null,
      unreadableDirs: 0,
      entries: [
        {
          id: "d-000000000000004",
          path: "C:\\Users\\me\\AppData\\Local\\MaybeUserData",
          bytes: 1024,
          files: 2,
          deltaBytes: null,
          deltaDays: null,
          isUserData: false,
          newestMtime: 0,
        },
      ],
      baselineAt: null,
      baselineDays: null,
      lastSnapshotAt: null,
      error: null,
    });
    await openFold(/空间分析/);

    // 前端以为不是用户数据 → 直接发请求；后端否决，转成确认弹窗而不是红字
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "放入隔离区" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(quarantineCommandCalls()).toHaveLength(1);
    expect(quarantineCommandCalls()[0][1]).toMatchObject({ confirmUserData: false });
    const dialog = screen.getByRole("alertdialog", { name: "这是用户数据目录" });

    await act(async () => {
      fireEvent.click(within(dialog).getByRole("button", { name: "确认放入隔离区" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(quarantineCommandCalls()).toHaveLength(2);
    expect(quarantineCommandCalls()[1][1]).toMatchObject({ confirmUserData: true });
  });

  it("放入隔离区成功时清掉上一次失败的红字（否则会被读成本次失败）", async () => {
    let shouldFail = true;
    stubCommands({
      disk_cleanup_quarantine_discovery: () => {
        if (shouldFail) throw new Error("临时失败");
        return null;
      },
    });
    await mount();
    await pushDiscovery({
      jobId: "9",
      phase: "done",
      volume: "C:\\",
      reportDepth: 4,
      dirsVisited: 10,
      current: null,
      unreadableDirs: 0,
      entries: [
        {
          id: "d-000000000000005",
          path: "C:\\Windows\\Temp\\StaleCache",
          bytes: 1024,
          files: 2,
          deltaBytes: null,
          deltaDays: null,
          isUserData: false,
          newestMtime: 0,
        },
      ],
      baselineAt: null,
      baselineDays: null,
      lastSnapshotAt: null,
      error: null,
    });
    await openFold(/空间分析/);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "放入隔离区" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByText(/临时失败/)).toBeInTheDocument();

    // 第二次成功：新动作开始时必须把旧红字清掉
    shouldFail = false;
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "放入隔离区" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.queryByText(/临时失败/)).not.toBeInTheDocument();
  });

  it("无边框窗口自带关闭入口（调 hide 命令，窗口只是藏起来）", async () => {
    await mount();
    const close = screen.getByRole("button", { name: "关闭系统清理" });
    await act(async () => {
      fireEvent.click(close);
      await Promise.resolve();
    });
    expect(mockInvoke).toHaveBeenCalledWith("hide_system_cleaner_window");
  });

  it("审计日志：展开时才去拉，且能按规则/路径筛选", async () => {
    await mount();
    // 折叠行展开即拉取；没展开之前不该去读用户路径
    expect(mockInvoke).not.toHaveBeenCalledWith("disk_cleanup_audit_list", expect.anything());

    stubCommands({
      disk_cleanup_audit_list: () => [
        { jobId: "1750000000000", modifiedAt: "2026-09-29T16:00:00+08:00", sizeBytes: 2048 },
      ],
      disk_cleanup_audit_read: (args) => {
        const entries = [
          {
            kind: "entry",
            ts: "2026-09-29T16:00:01+08:00",
            ruleId: "temp-user",
            action: "deleted",
            path: "C:\\Users\\me\\AppData\\Local\\Temp\\a.tmp",
            bytes: 1024,
          },
          {
            kind: "entry",
            ts: "2026-09-29T16:00:02+08:00",
            ruleId: "recycle-bin",
            action: "failed",
            path: "<recycle-bin:fixed-volumes>",
            bytes: 0,
          },
        ];
        const filter = String(args?.filter ?? "")
          .trim()
          .toLowerCase();
        const matched = filter
          ? entries.filter(
              (entry) =>
                entry.path.toLowerCase().includes(filter) ||
                entry.ruleId.toLowerCase().includes(filter),
            )
          : entries;
        const limit = Number(args?.limit ?? matched.length);
        return {
          totalEntries: entries.length,
          matchedEntries: matched.length,
          entries: matched.slice(0, limit),
        };
      },
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /审计日志/ }));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByText("已删除")).toBeInTheDocument();
    expect(screen.getByText("失败")).toBeInTheDocument();
    expect(screen.getByText(/共 2 条/)).toBeInTheDocument();

    // 筛选：按路径片段
    await act(async () => {
      fireEvent.change(screen.getByPlaceholderText("规则 id 或路径片段"), {
        target: { value: "recycle" },
      });
      // 筛选输入有防抖，等一拍再断言后台请求与结果
      await new Promise((resolve) => setTimeout(resolve, 200));
    });
    expect(screen.getByText(/共 1 条/)).toBeInTheDocument();
    expect(screen.getByText(/全部 2 条/)).toBeInTheDocument();
    // 筛选交给后端做：请求里带上了筛选词和页大小
    expect(mockInvoke).toHaveBeenCalledWith("disk_cleanup_audit_read", {
      jobId: "1750000000000",
      filter: "recycle",
      offset: 0,
      limit: 200,
    });
  });

  it("审计读取失败后再次读取成功会清掉旧错误提示", async () => {
    await mount();
    let reads = 0;
    stubCommands({
      disk_cleanup_audit_list: () => [
        { jobId: "1750000000000", modifiedAt: "2026-09-29T16:00:00+08:00", sizeBytes: 2048 },
      ],
      disk_cleanup_audit_read: () => {
        reads += 1;
        if (reads === 2) return Promise.reject("读取审计日志失败");
        return {
          totalEntries: 1,
          matchedEntries: 1,
          entries: [
            {
              kind: "entry",
              ts: "2026-09-29T16:00:01+08:00",
              ruleId: "temp-user",
              action: "deleted",
              path: "C:\\Temp\\a.tmp",
              bytes: 1024,
            },
          ],
        };
      },
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /审计日志/ }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByText("已删除")).toBeInTheDocument();

    // 第一次筛选读取失败：显示错误
    await act(async () => {
      fireEvent.change(screen.getByPlaceholderText("规则 id 或路径片段"), {
        target: { value: "a" },
      });
      await new Promise((resolve) => setTimeout(resolve, 200));
    });
    expect(screen.getByText(/读取审计日志失败/)).toBeInTheDocument();

    // 再次筛选成功：旧错误必须被清掉
    await act(async () => {
      fireEvent.change(screen.getByPlaceholderText("规则 id 或路径片段"), {
        target: { value: "b" },
      });
      await new Promise((resolve) => setTimeout(resolve, 200));
    });
    expect(screen.queryByText(/读取审计日志失败/)).toBeNull();
  });

  it("发现目标可以取消选择（只传 id，不传路径）", async () => {
    await mount();
    await pushStatus({
      jobId: "1",
      phase: "ready",
      dryRun: true,
      currentRule: null,
      progress: null,
      reports: [],
      totals: {},
      advice: [],
      ledger: LEDGER,
      freeBefore: null,
      freeAfter: null,
      discoveries: [
        {
          id: "d-000000000000009",
          displayPath: "D:\\BigCache",
          bytes: 4096,
          files: 2,
          isUserData: false,
        },
      ],
      error: null,
      rulesError: null,
    });

    // 已挑选的发现目标收在「隔离区」折叠区里，先展开
    await openFold(/隔离区/);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "取消选择" }));
      await Promise.resolve();
    });
    expect(mockInvoke).toHaveBeenCalledWith("disk_cleanup_forget_discovery", {
      discoveryId: "d-000000000000009",
    });
  });

  it("隔离区为空时给出可操作的说明，而不是一片空白", async () => {
    await mount();
    await openFold(/隔离区/);
    expect(screen.getByText(/隔离区是空的/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /添加目录/ })).toBeInTheDocument();
  });

  it("占用发现：没有历史快照时明说「没有增量数据」，而不是显示 +0", async () => {
    await mount();
    await pushDiscovery({
      jobId: "9",
      phase: "done",
      volume: "C:\\",
      reportDepth: 4,
      dirsVisited: 1234,
      current: null,
      unreadableDirs: 3,
      entries: [
        {
          id: "d-000000000000001",
          path: "C:\\Users\\me\\AppData\\Local\\SomeCache",
          bytes: 5 * 1024 * 1024 * 1024,
          files: 12000,
          deltaBytes: null,
          deltaDays: null,
          isUserData: false,
          newestMtime: 0,
        },
        {
          // 没能过闸一的目标：没有 id
          id: null,
          path: "C:\\Windows\\System32",
          bytes: 1024,
          files: 4,
          deltaBytes: null,
          deltaDays: null,
          isUserData: false,
          newestMtime: 0,
        },
      ],
      baselineAt: null,
      baselineDays: null,
      lastSnapshotAt: "2026-09-29T13:00:00+08:00",
      error: null,
    });

    // 占用发现收在「空间分析」折叠区里
    await openFold(/空间分析/);
    expect(screen.getByText(/还没有更早的快照/)).toBeInTheDocument();
    expect(screen.getByText(/3 个目录读不到/)).toBeInTheDocument();
    expect(screen.getByText(/5\.0 GB · 12000 个文件/)).toBeInTheDocument();
    // 没有 id 的那一条不能给出清理入口
    const buttons = screen.getAllByRole("button", { name: "放入隔离区" }) as HTMLButtonElement[];
    expect(buttons[0].disabled).toBe(false);
    expect(buttons[1].disabled).toBe(true);
  });

  it("占用发现：有增量时列出「在增长」榜单", async () => {
    await mount();
    await pushDiscovery({
      jobId: "9",
      phase: "done",
      volume: "C:\\",
      reportDepth: 4,
      dirsVisited: 10,
      current: null,
      unreadableDirs: 0,
      entries: [
        {
          id: "d-000000000000002",
          path: "C:\\Users\\me\\AppData\\Local\\Temp\\Leaky",
          bytes: 17 * 1024 * 1024 * 1024,
          files: 1935,
          deltaBytes: 5 * 1024 * 1024 * 1024,
          deltaDays: 7,
          isUserData: false,
          newestMtime: 0,
        },
      ],
      baselineAt: "2026-09-22T13:00:00+08:00",
      baselineDays: 7,
      lastSnapshotAt: "2026-09-29T13:00:00+08:00",
      error: null,
    });

    await openFold(/空间分析/);
    expect(screen.getByText("在增长")).toBeInTheDocument();
    // 同一条会同时出现在「在增长」与「占用最大」两个榜单里
    expect(screen.getAllByText(/7 天内 \+5\.0 GB/).length).toBeGreaterThanOrEqual(1);
  });

  it("体积数字：没扫过写「未扫描」，扫过但没东西写「0 B」——两者不能是同一个符号", async () => {
    await mount();

    // 还没扫描：两项都要说清楚"还没扫过"，不能再借「——」这个"不可知"符号
    expect(ruleSize(/用户临时文件/)).toBe("未扫描");
    expect(ruleSize(/回收站/)).toBe("未扫描");

    await pushReports([
      ruleReport("temp-user"),
      ruleReport("recycle-bin", { bytesDeleted: 2 * 1024 ** 3 }),
    ]);

    // 扫过了：确实为空就是「0 B」，有东西就是真实体积
    expect(ruleSize(/用户临时文件/)).toBe("0 B");
    expect(ruleSize(/回收站/)).toBe("2.0 GB");
    expect(screen.queryByText("未扫描")).not.toBeInTheDocument();

    // 非 ok 状态下的 0 **不是**「0 B」：取消 / 失败时 stats 只统计到中断那一刻，
    // 那个 0 是"没量到"而不是"没有"，继续用「——」表示不可知。
    await pushReports([
      ruleReport("temp-user"),
      ruleReport("recycle-bin", { status: "cancelled" }),
    ]);
    expect(ruleSize(/用户临时文件/)).toBe("0 B");
    expect(ruleSize(/回收站/)).toBe("——");

    // 但真删掉了一些就照实显示 —— 宁可少报，不可多报
    await pushReports([
      ruleReport("temp-user"),
      ruleReport("recycle-bin", { status: "failed", bytesDeleted: 1024 * 1024 }),
    ]);
    expect(ruleSize(/回收站/)).toBe("1.0 MB");
  });

  it("详情里的「目标」同样区分「没扫过」与「扫过但没命中」", async () => {
    await mount();
    await toggleRuleDetail(/用户临时文件/);
    expect(screen.getByText(/目标：未扫描/)).toBeInTheDocument();

    // 扫过但没命中：`targetDisplay` 是空的，此时说"未扫描"是撒谎
    await pushReports([ruleReport("temp-user", { status: "no-target", targetDisplay: "" })]);

    expect(screen.getByText(/目标：本次没有可列出的目标/)).toBeInTheDocument();
    expect(ruleSize(/用户临时文件/)).toBe("未安装");
  });

  it("「清空隔离区」必须先确认：写明条数与用户数据条数，取消时不发 purge", async () => {
    await mountQuarantinePanel();

    fireEvent.click(screen.getByRole("button", { name: "清空隔离区" }));

    const dialog = screen.getByRole("alertdialog", { name: "清空隔离区？" });
    expect(dialog.textContent).toContain("2 个条目");
    expect(dialog.textContent).toContain("1 个属于用户数据");
    // 弹窗不在滚动区里：滚动位置不影响它是否可见
    expect(dialog.closest(".cleaner-scroll")).toBeNull();
    // 弹窗出现时还没删任何东西
    expect(purgeCommandCalls()).toHaveLength(0);

    // 取消：磁盘与清单都不动
    fireEvent.click(within(dialog).getByRole("button", { name: "取消" }));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(purgeCommandCalls()).toHaveLength(0);

    // 再次打开并确认，才真正发出清空
    fireEvent.click(screen.getByRole("button", { name: "清空隔离区" }));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "清空" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(mockInvoke).toHaveBeenCalledWith("disk_cleanup_quarantine_purge_all");
  });

  it("单条「彻底删除」必须先确认，取消时不会调用 purge", async () => {
    await mountQuarantinePanel();

    // 两行各有一个「彻底删除」，先处理第一条（用户数据）
    fireEvent.click(screen.getAllByRole("button", { name: "彻底删除" })[0]);

    const dialog = screen.getByRole("alertdialog", { name: "彻底删除这条内容？" });
    expect(dialog.textContent).toContain("1 个条目");
    expect(dialog.textContent).toContain("1 个属于用户数据");
    expect(dialog.textContent).toContain("C:\\Users\\me\\AppData\\Local\\OldData");
    expect(dialog.closest(".cleaner-scroll")).toBeNull();
    expect(purgeCommandCalls()).toHaveLength(0);

    fireEvent.click(within(dialog).getByRole("button", { name: "取消" }));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(purgeCommandCalls()).toHaveLength(0);

    fireEvent.click(screen.getAllByRole("button", { name: "彻底删除" })[0]);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "永久删除" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(mockInvoke).toHaveBeenCalledWith("disk_cleanup_quarantine_purge", {
      entryId: "q-1",
    });
  });

  it("规则表加载失败时，审计日志与隔离区仍然可见（隔离区只留查看与恢复）", async () => {
    stubCommands({
      disk_cleanup_rules: () => ({ rules: [], rulesError: "规则表校验失败：红线前缀被改写" }),
      disk_cleanup_quarantine_list: () => QUARANTINE_ENTRIES,
      disk_cleanup_audit_list: () => [],
    });
    await mount();
    await act(async () => {
      for (let i = 0; i < 4; i += 1) await Promise.resolve();
    });

    // 清理功能本身仍然被挡：失败提示必须还在
    expect(screen.getByText("清理功能不可用")).toBeInTheDocument();
    expect(screen.getByText(/规则表校验失败：红线前缀被改写/)).toBeInTheDocument();

    // 审计入口在失败分支之外：展开后真的去读历史任务
    await openFold(/审计日志/);
    expect(mockInvoke).toHaveBeenCalledWith("disk_cleanup_audit_list");
    expect(screen.getByText("还没有任何清理记录（扫描不写日志）。")).toBeInTheDocument();

    // 隔离区清单能看，恢复入口保留；会改动磁盘的操作先收起来
    await openFold(/隔离区/);
    expect(screen.getByText(/OldData/)).toBeInTheDocument();
    expect(screen.getAllByRole("button", { name: "恢复" })).toHaveLength(2);
    expect(screen.queryByRole("button", { name: "彻底删除" })).toBeNull();
    expect(screen.queryByRole("button", { name: "清空隔离区" })).toBeNull();
    expect(screen.queryByRole("button", { name: "添加目录…" })).toBeNull();
  });

  it("隔离区超过 20 条时给出「还有 N 条」与展开入口，第 21 条可操作", async () => {
    // 25 条：首屏只列 20 条，剩下的既要有提示，也要真能展开出来操作。
    const manyEntries = Array.from({ length: 25 }, (_, index) => ({
      ...QUARANTINE_ENTRIES[1],
      id: `q-${index + 1}`,
      seq: index + 1,
      originalPath: `C:\\Quarantine\\Item-${String(index + 1).padStart(2, "0")}`,
    }));
    stubCommands({ disk_cleanup_quarantine_list: () => manyEntries });
    await mount();
    await act(async () => {
      for (let i = 0; i < 4; i += 1) await Promise.resolve();
    });
    await openFold(/隔离区/);

    // 折叠行 badge 仍显示真实总数，而不是首屏渲染的条数
    expect(screen.getByText(/25 条/)).toBeInTheDocument();
    // 首屏 20 条，第 21 条还没有 DOM，但有明确提示与两个展开入口
    expect(screen.getAllByRole("button", { name: "恢复" })).toHaveLength(20);
    expect(screen.queryByText("C:\\Quarantine\\Item-21")).toBeNull();
    expect(screen.getByText(/还有 5 条未显示/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "再显示 5 条" })).toBeInTheDocument();

    // 「再显示」按步长增量展开：25 条一次就全出来了
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "再显示 5 条" }));
      await Promise.resolve();
    });
    expect(screen.getAllByRole("button", { name: "恢复" })).toHaveLength(25);
    expect(screen.queryByText(/还有 \d+ 条未显示/)).toBeNull();

    // 「收起」回到首屏，提示与入口随之回来
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "收起" }));
      await Promise.resolve();
    });
    expect(screen.getAllByRole("button", { name: "恢复" })).toHaveLength(20);
    expect(screen.getByText(/还有 5 条未显示/)).toBeInTheDocument();

    // 「显示全部」之后第 21 条出现，并且恢复入口真的能用
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "显示全部" }));
      await Promise.resolve();
    });
    const row21 = screen.getByText("C:\\Quarantine\\Item-21").closest(".cleaner-quarantine-row");
    expect(row21).not.toBeNull();
    await act(async () => {
      fireEvent.click(within(row21 as HTMLElement).getByRole("button", { name: "恢复" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(mockInvoke).toHaveBeenCalledWith("disk_cleanup_quarantine_restore", {
      entryId: "q-21",
    });
  });
});
