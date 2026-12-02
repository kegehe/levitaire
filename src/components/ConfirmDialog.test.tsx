import { useState } from "react";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import ConfirmDialog from "./ConfirmDialog";

/**
 * 统一确认弹窗的交互契约（见组件头部注释）。
 *
 * 这些行为是**安全语义**的一部分（焦点默认落在「取消」、Esc 取消、禁用原因可读屏），
 * 被所有破坏性操作复用，因此单独钉住，而不是只靠各工具里的间接用例。
 */

function Harness({ onCancel }: { onCancel?: () => void }) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        打开确认
      </button>
      <ConfirmDialog
        open={open}
        title="确认删除？"
        description="这条内容会被删除。"
        confirmLabel="删除"
        onConfirm={() => {}}
        onCancel={() => {
          setOpen(false);
          onCancel?.();
        }}
      />
    </>
  );
}

/** 打开 Harness 里的弹窗。jsdom 的 click 不移动焦点；真浏览器点按钮会把焦点给它。 */
function openHarnessDialog() {
  const trigger = screen.getByRole("button", { name: "打开确认" });
  trigger.focus();
  fireEvent.click(trigger);
  return { trigger, dialog: screen.getByRole("alertdialog", { name: "确认删除？" }) };
}

describe("ConfirmDialog", () => {
  it("关闭时不渲染任何东西", () => {
    render(
      <ConfirmDialog open={false} title="确认删除？" onConfirm={() => {}} onCancel={() => {}} />,
    );
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });

  it("打开后：焦点在「取消」上，说明挂在无障碍描述里", () => {
    render(<Harness />);
    const { dialog } = openHarnessDialog();
    expect(dialog).toHaveAttribute("aria-modal", "true");
    expect(dialog).toHaveAccessibleDescription(/这条内容会被删除/);
    expect(document.activeElement).toBe(within(dialog).getByRole("button", { name: "取消" }));
  });

  it("confirmDisabledReason：确认钮禁用，原因写进卡片并可被读屏读到", () => {
    render(
      <ConfirmDialog
        open
        title="确认删除？"
        description="这条内容会被删除。"
        confirmLabel="删除"
        confirmDisabledReason="当前有任务在进行中：等它结束再确认。"
        onConfirm={() => {}}
        onCancel={() => {}}
      />,
    );
    expect(screen.getByRole("button", { name: "删除" })).toBeDisabled();
    expect(screen.getByRole("alertdialog", { name: "确认删除？" })).toHaveAccessibleDescription(
      /当前有任务在进行中/,
    );
  });

  it("Esc 取消；关闭后焦点还给触发按钮", () => {
    const onCancel = vi.fn();
    render(<Harness onCancel={onCancel} />);
    const { trigger } = openHarnessDialog();

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });

  it("Tab 只在启用按钮间循环：确认禁用时停在「取消」上，不会静默逃出卡片", () => {
    render(
      <ConfirmDialog
        open
        title="确认删除？"
        description="这条内容会被删除。"
        confirmLabel="删除"
        confirmDisabledReason="当前有任务在进行中：等它结束再确认。"
        onConfirm={() => {}}
        onCancel={() => {}}
      />,
    );
    const cancel = screen.getByRole("button", { name: "取消" });
    expect(document.activeElement).toBe(cancel);
    fireEvent.keyDown(window, { key: "Tab" });
    expect(document.activeElement).toBe(cancel);
    fireEvent.keyDown(window, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(cancel);
  });

  it("点遮罩取消，点卡片本身不取消", () => {
    const onCancel = vi.fn();
    render(
      <ConfirmDialog
        open
        title="确认删除？"
        description="这条内容会被删除。"
        onConfirm={() => {}}
        onCancel={onCancel}
      />,
    );
    fireEvent.pointerDown(screen.getByRole("alertdialog", { name: "确认删除？" }));
    expect(onCancel).not.toHaveBeenCalled();
    fireEvent.pointerDown(screen.getByRole("presentation"));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("确认按钮点击后触发 onConfirm", () => {
    const onConfirm = vi.fn();
    render(
      <ConfirmDialog
        open
        danger
        title="确认删除？"
        description="这条内容会被删除。"
        confirmLabel="删除"
        onConfirm={onConfirm}
        onCancel={() => {}}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "删除" }));
    expect(onConfirm).toHaveBeenCalledTimes(1);
  });
});
