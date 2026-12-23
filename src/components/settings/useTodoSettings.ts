import { useCallback, useState } from "react";
import type { KeyboardEvent } from "react";
import { invoke } from "@tauri-apps/api/core";

export type TodoSaveStatus = "idle" | "saved" | "error";

/** 待办清单页签的状态、懒加载与快捷键保存逻辑。 */
export function useTodoSettings(checkHotkeyConflicts: () => Promise<void>) {
  const [todoRemindersEnabled, setTodoRemindersEnabled] = useState(true);
  const [todoReminderSound, setTodoReminderSound] = useState("tone");
  const [todoQuickAddHotkey, setTodoQuickAddHotkey] = useState("Ctrl+Alt+T");
  const [todoQuickAddRecording, setTodoQuickAddRecording] = useState(false);
  const [todoQuickAddStatus, setTodoQuickAddStatus] = useState<TodoSaveStatus>("idle");
  const [todoQuickAddError, setTodoQuickAddError] = useState("");

  const loadTodoSettings = useCallback(() => {
    void Promise.allSettled([
      invoke<boolean>("get_todo_reminders_enabled"),
      invoke<string>("get_todo_reminder_sound"),
      invoke<string>("get_todo_quick_add_hotkey"),
    ]).then(([reminders, sound, quickAdd]) => {
      if (reminders.status === "fulfilled") setTodoRemindersEnabled(reminders.value);
      if (sound.status === "fulfilled") setTodoReminderSound(sound.value);
      if (quickAdd.status === "fulfilled") setTodoQuickAddHotkey(quickAdd.value);
    });
  }, []);

  const saveTodoQuickAddHotkey = useCallback(
    async (hotkey: string) => {
      const previous = todoQuickAddHotkey;
      setTodoQuickAddHotkey(hotkey);
      try {
        await invoke("set_todo_quick_add_hotkey", { hotkey });
        void checkHotkeyConflicts();
        setTodoQuickAddStatus("saved");
        setTodoQuickAddError("");
        setTimeout(() => setTodoQuickAddStatus("idle"), 2000);
      } catch (error) {
        setTodoQuickAddHotkey(previous);
        setTodoQuickAddStatus("error");
        setTodoQuickAddError(String(error));
      }
    },
    [checkHotkeyConflicts, todoQuickAddHotkey],
  );

  const handleTodoQuickAddKeyDown = (event: KeyboardEvent) => {
    if (!todoQuickAddRecording) return;
    event.preventDefault();
    const modifiers: string[] = [];
    if (event.ctrlKey) modifiers.push("Ctrl");
    if (event.altKey) modifiers.push("Alt");
    if (event.shiftKey) modifiers.push("Shift");
    if (event.metaKey) modifiers.push("Win");
    if (["Control", "Alt", "Shift", "Meta"].includes(event.key)) return;
    if (event.key === "Escape") {
      setTodoQuickAddRecording(false);
      return;
    }
    const isFKey = /^F([1-9]|1[0-2])$/.test(event.key);
    if (modifiers.length === 0 && !isFKey) {
      setTodoQuickAddError("快捷键需包含修饰键，或使用 F1-F12");
      return;
    }
    const mainKey = isFKey ? event.key : event.key.length === 1 ? event.key.toUpperCase() : "";
    if (!mainKey) {
      setTodoQuickAddError("不支持的按键");
      return;
    }
    setTodoQuickAddRecording(false);
    setTodoQuickAddError("");
    void saveTodoQuickAddHotkey([...modifiers, mainKey].join("+"));
  };

  const clearTodoQuickAddHotkey = () => {
    void saveTodoQuickAddHotkey("");
  };

  return {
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
    loadTodoSettings,
    handleTodoQuickAddKeyDown,
    clearTodoQuickAddHotkey,
  };
}
