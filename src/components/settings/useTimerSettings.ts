import { useCallback, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { emit } from "@tauri-apps/api/event";
import {
  DEFAULT_POMODORO_CONFIG,
  fetchPomodoroConfig,
  savePomodoroConfig,
  type PomodoroConfig,
} from "../../constants/pomodoroConfig";

export type TimerSaveStatus = "idle" | "saved" | "error";

/** 时间工具页签（含番茄钟）的状态、懒加载与保存逻辑。 */
export function useTimerSettings() {
  const [timerRemindersEnabled, setTimerRemindersEnabled] = useState(true);
  const [timerReminderSound, setTimerReminderSound] = useState("tone");
  const [timerLunarEnabled, setTimerLunarEnabled] = useState(true);
  const [pomodoroConfig, setPomodoroConfig] = useState<PomodoroConfig>(DEFAULT_POMODORO_CONFIG);
  const [pomodoroStatus, setPomodoroStatus] = useState<TimerSaveStatus>("idle");
  const pomodoroConfigRef = useRef<PomodoroConfig>(DEFAULT_POMODORO_CONFIG);
  const pomodoroSaveQueueRef = useRef<Promise<void>>(Promise.resolve());
  const pomodoroSaveVersionRef = useRef(0);

  const loadTimerSettings = useCallback(() => {
    void Promise.allSettled([
      invoke<boolean>("get_timer_reminders_enabled"),
      invoke<string>("get_timer_reminder_sound"),
      invoke<boolean>("get_timer_lunar_enabled"),
    ]).then(([reminders, sound, lunar]) => {
      if (reminders.status === "fulfilled") setTimerRemindersEnabled(reminders.value);
      if (sound.status === "fulfilled") {
        setTimerReminderSound(sound.value === "none" ? "none" : "tone");
      }
      if (lunar.status === "fulfilled") setTimerLunarEnabled(lunar.value);
    });
    // 番茄钟已并入时间工具：配置跟随同一页签一起拉取
    fetchPomodoroConfig()
      .then((config) => {
        if (pomodoroSaveVersionRef.current === 0) {
          pomodoroConfigRef.current = config;
          setPomodoroConfig(config);
        }
      })
      .catch(() => {});
  }, []);

  const updatePomodoroConfig = useCallback((partial: Partial<PomodoroConfig>) => {
    const previous = pomodoroConfigRef.current;
    const next = { ...previous, ...partial };
    // 提醒方式变更时同步兼容布尔字段（notifySound），保持两者一致
    if (partial.notifySoundType !== undefined) {
      next.notifySound = partial.notifySoundType !== "none";
    }
    const version = ++pomodoroSaveVersionRef.current;
    pomodoroConfigRef.current = next;
    setPomodoroConfig(next);
    emit("levitaire-pomodoro-config-changed", next);

    const save = pomodoroSaveQueueRef.current
      .catch(() => undefined)
      .then(() => savePomodoroConfig(next));
    pomodoroSaveQueueRef.current = save;
    void save
      .then(() => {
        if (version !== pomodoroSaveVersionRef.current) return;
        setPomodoroStatus("saved");
        setTimeout(() => setPomodoroStatus("idle"), 1500);
      })
      .catch((err) => {
        if (version !== pomodoroSaveVersionRef.current) return;
        console.error("Failed to save pomodoro config:", err);
        pomodoroConfigRef.current = previous;
        setPomodoroConfig(previous);
        emit("levitaire-pomodoro-config-changed", previous);
        setPomodoroStatus("error");
        setTimeout(() => setPomodoroStatus("idle"), 3000);
      });
  }, []);

  return {
    timerRemindersEnabled,
    setTimerRemindersEnabled,
    timerReminderSound,
    setTimerReminderSound,
    timerLunarEnabled,
    setTimerLunarEnabled,
    pomodoroConfig,
    pomodoroStatus,
    loadTimerSettings,
    updatePomodoroConfig,
  };
}
