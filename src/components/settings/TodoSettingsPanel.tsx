import type { ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import Icon from "../Icon";
import type { TodoSaveStatus } from "./useTodoSettings";

type Props = {
  todoEnabled: boolean;
  autostartIds: string[];
  autostartLoaded: boolean;
  autostartError: boolean;
  onToggleAutostart: (id: string) => void;
  todoRemindersEnabled: boolean;
  setTodoRemindersEnabled: (value: boolean) => void;
  todoReminderSound: string;
  setTodoReminderSound: (value: string) => void;
  todoQuickAddHotkey: string;
  todoQuickAddRecording: boolean;
  setTodoQuickAddRecording: (value: boolean) => void;
  todoQuickAddStatus: TodoSaveStatus;
  todoQuickAddError: string;
  setTodoQuickAddError: (value: string) => void;
  onTodoQuickAddKeyDown: (event: React.KeyboardEvent) => void;
  onClearTodoQuickAddHotkey: () => void;
  renderHotkeyConflict: (id: string) => ReactNode;
};

/** 待办清单页签。 */
export default function TodoSettingsPanel({
  todoEnabled,
  autostartIds,
  autostartLoaded,
  autostartError,
  onToggleAutostart,
  todoRemindersEnabled,
  setTodoRemindersEnabled,
  todoReminderSound,
  setTodoReminderSound,
  todoQuickAddHotkey,
  todoQuickAddRecording,
  setTodoQuickAddRecording,
  todoQuickAddStatus,
  todoQuickAddError,
  setTodoQuickAddError,
  onTodoQuickAddKeyDown,
  onClearTodoQuickAddHotkey,
  renderHotkeyConflict,
}: Props) {
  return (
    <>
      <h2 className="settings-panel-title">待办清单</h2>
      <p className="settings-panel-desc">管理待办悬浮窗和任务提醒。</p>
      <div className="settings-item">
        <label className={`settings-checkbox-label${todoEnabled ? "" : " is-disabled"}`}>
          <input
            type="checkbox"
            checked={autostartIds.includes("todo")}
            disabled={!autostartLoaded || !todoEnabled}
            onChange={() => onToggleAutostart("todo")}
          />
          <span>启动时自动打开</span>
        </label>
        {!autostartLoaded && <span className="settings-hint">正在读取配置…</span>}
        {autostartLoaded && !todoEnabled && (
          <span className="settings-hint">请先在悬浮球面板中启用待办清单</span>
        )}
        {autostartError && (
          <span className="settings-hint" style={{ color: "var(--color-danger-fg)" }}>
            设置失败
          </span>
        )}
      </div>
      <div className="settings-item">
        <label className="settings-checkbox-label">
          <input
            type="checkbox"
            checked={todoRemindersEnabled}
            onChange={(event) => {
              const value = event.target.checked;
              setTodoRemindersEnabled(value);
              invoke("set_todo_reminders_enabled", { enabled: value }).catch(() =>
                setTodoRemindersEnabled(!value),
              );
            }}
          />
          <span>启用任务提醒</span>
        </label>
      </div>
      <div className="settings-item settings-row">
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-todo-sound">
            提醒声音
          </label>
          <select
            id="settings-todo-sound"
            className="settings-select"
            value={todoReminderSound}
            onChange={(event) => {
              const value = event.target.value;
              setTodoReminderSound(value);
              invoke("set_todo_reminder_sound", { sound: value }).catch(() =>
                setTodoReminderSound(todoReminderSound),
              );
            }}
          >
            <option value="tone">提示音</option>
            <option value="none">静音</option>
          </select>
        </div>
      </div>
      <div className="settings-item">
        <label className="settings-label" htmlFor="settings-todo-quick-add-hotkey">
          快速添加快捷键
        </label>
        <div className="settings-inline-group">
          <input
            id="settings-todo-quick-add-hotkey"
            type="text"
            value={todoQuickAddRecording ? "按下组合键…" : todoQuickAddHotkey}
            readOnly
            placeholder="点击设置快捷键"
            onFocus={() => {
              setTodoQuickAddRecording(true);
              setTodoQuickAddError("");
            }}
            onBlur={() => setTodoQuickAddRecording(false)}
            onKeyDown={onTodoQuickAddKeyDown}
            className="settings-input"
            style={{ width: 180 }}
          />
          {todoQuickAddHotkey && (
            <button
              className="settings-toggle-btn"
              onClick={onClearTodoQuickAddHotkey}
              title="清除快捷键"
              aria-label="清除快捷键"
            >
              <Icon name="X" size={16} />
            </button>
          )}
          {renderHotkeyConflict("todo-quick-add")}
          {todoQuickAddStatus === "saved" && <span className="settings-hint">已保存</span>}
          {todoQuickAddStatus === "error" && (
            <span className="settings-hint" style={{ color: "var(--color-danger-fg)" }}>
              保存失败
            </span>
          )}
        </div>
        <p className="settings-hint">在任意应用中唤起待办并聚焦新任务输入框。</p>
        {todoQuickAddError && (
          <p className="settings-hint" style={{ color: "var(--color-danger-fg)" }}>
            {todoQuickAddError}
          </p>
        )}
      </div>
    </>
  );
}
