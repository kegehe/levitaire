import { invoke } from "@tauri-apps/api/core";
import {
  POMODORO_LONG_BREAK_OPTIONS,
  POMODORO_NOTIFY_SOUND_OPTIONS,
  POMODORO_ROUNDS_OPTIONS,
  POMODORO_SHORT_BREAK_OPTIONS,
  POMODORO_WORK_OPTIONS,
  type PomodoroConfig,
  type PomodoroNotifySound,
} from "../../constants/pomodoroConfig";
import type { TimerSaveStatus } from "./useTimerSettings";

type Props = {
  timerEnabled: boolean;
  autostartIds: string[];
  autostartLoaded: boolean;
  autostartError: boolean;
  onToggleAutostart: (id: string) => void;
  timerRemindersEnabled: boolean;
  setTimerRemindersEnabled: (value: boolean) => void;
  timerReminderSound: string;
  setTimerReminderSound: (value: string) => void;
  timerLunarEnabled: boolean;
  setTimerLunarEnabled: (value: boolean) => void;
  pomodoroConfig: PomodoroConfig;
  pomodoroStatus: TimerSaveStatus;
  updatePomodoroConfig: (partial: Partial<PomodoroConfig>) => void;
};

/** 时间工具页签（时钟 / 倒计时 / 番茄钟 / 秒表 / 日历）。 */
export default function TimerSettingsPanel({
  timerEnabled,
  autostartIds,
  autostartLoaded,
  autostartError,
  onToggleAutostart,
  timerRemindersEnabled,
  setTimerRemindersEnabled,
  timerReminderSound,
  setTimerReminderSound,
  timerLunarEnabled,
  setTimerLunarEnabled,
  pomodoroConfig,
  pomodoroStatus,
  updatePomodoroConfig,
}: Props) {
  return (
    <>
      <h2 className="settings-panel-title">时间工具</h2>
      <p className="settings-panel-desc">管理时钟、倒计时、番茄钟、秒表和日历悬浮工具。</p>
      <div className="settings-item">
        <label className="settings-checkbox-label">
          <input
            type="checkbox"
            checked={timerRemindersEnabled}
            onChange={(event) => {
              const value = event.target.checked;
              setTimerRemindersEnabled(value);
              invoke("set_timer_reminders_enabled", { enabled: value }).catch(() =>
                setTimerRemindersEnabled(!value),
              );
            }}
          />
          <span>启用倒计时提醒</span>
        </label>
      </div>
      <div className="settings-item">
        <label className="settings-checkbox-label">
          <input
            type="checkbox"
            checked={timerLunarEnabled}
            onChange={(event) => {
              const value = event.target.checked;
              setTimerLunarEnabled(value);
              invoke("set_timer_lunar_enabled", { enabled: value }).catch(() =>
                setTimerLunarEnabled(!value),
              );
            }}
          />
          <span>显示农历日期</span>
        </label>
      </div>
      <div className="settings-item settings-row">
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-timer-sound">
            提醒声音
          </label>
          <select
            id="settings-timer-sound"
            className="settings-select"
            value={timerReminderSound}
            onChange={(event) => {
              const value = event.target.value;
              setTimerReminderSound(value);
              invoke("set_timer_reminder_sound", { sound: value }).catch(() =>
                setTimerReminderSound(timerReminderSound),
              );
            }}
          >
            <option value="tone">提示音</option>
            <option value="none">静音</option>
          </select>
        </div>
      </div>
      <div className="settings-item">
        <label className={`settings-checkbox-label${timerEnabled ? "" : " is-disabled"}`}>
          <input
            type="checkbox"
            checked={autostartIds.includes("timer")}
            disabled={!autostartLoaded || !timerEnabled}
            onChange={() => onToggleAutostart("timer")}
          />
          <span>启动时自动打开</span>
        </label>
        {!autostartLoaded && <span className="settings-hint">正在读取配置…</span>}
        {autostartLoaded && !timerEnabled && (
          <span className="settings-hint">请先在悬浮球面板中启用时间工具</span>
        )}
        {autostartError && (
          <span className="settings-hint" style={{ color: "var(--color-danger-fg)" }}>
            设置失败
          </span>
        )}
      </div>
      <div className="settings-item">
        <span className="settings-hint">
          倒计时结束时会播放提示音并发送系统通知；计时器状态会在应用重启后恢复。
        </span>
      </div>

      <h3 className="settings-subsection-title">番茄钟</h3>
      <p className="settings-panel-desc">
        番茄钟是时间工具里的一个页签，计时在后端持续运行，隐藏窗口不会中断专注。
      </p>
      <div className="settings-item settings-row">
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-pomodoro-work">
            专注时长
          </label>
          <select
            id="settings-pomodoro-work"
            value={pomodoroConfig.workMinutes}
            onChange={(e) => updatePomodoroConfig({ workMinutes: Number(e.target.value) })}
            className="settings-select"
          >
            {POMODORO_WORK_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
        </div>
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-pomodoro-short">
            短休息
          </label>
          <select
            id="settings-pomodoro-short"
            value={pomodoroConfig.shortBreakMinutes}
            onChange={(e) => updatePomodoroConfig({ shortBreakMinutes: Number(e.target.value) })}
            className="settings-select"
          >
            {POMODORO_SHORT_BREAK_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
        </div>
      </div>
      <div className="settings-item settings-row">
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-pomodoro-long">
            长休息
          </label>
          <select
            id="settings-pomodoro-long"
            value={pomodoroConfig.longBreakMinutes}
            onChange={(e) => updatePomodoroConfig({ longBreakMinutes: Number(e.target.value) })}
            className="settings-select"
          >
            {POMODORO_LONG_BREAK_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
        </div>
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-pomodoro-rounds">
            长休息间隔
          </label>
          <select
            id="settings-pomodoro-rounds"
            value={pomodoroConfig.roundsBeforeLongBreak}
            onChange={(e) =>
              updatePomodoroConfig({ roundsBeforeLongBreak: Number(e.target.value) })
            }
            className="settings-select"
          >
            {POMODORO_ROUNDS_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
        </div>
      </div>
      <div className="settings-item">
        <label className="settings-checkbox-label">
          <input
            type="checkbox"
            checked={pomodoroConfig.autoStartNext}
            onChange={(e) => updatePomodoroConfig({ autoStartNext: e.target.checked })}
          />
          <span>到点自动开始下一阶段</span>
        </label>
      </div>
      <div className="settings-item settings-row">
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-pomodoro-notify">
            到点提醒
          </label>
          <select
            id="settings-pomodoro-notify"
            value={pomodoroConfig.notifySoundType}
            onChange={(e) =>
              updatePomodoroConfig({
                notifySoundType: e.target.value as PomodoroNotifySound,
              })
            }
            className="settings-select"
          >
            {POMODORO_NOTIFY_SOUND_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
        </div>
      </div>
      {pomodoroStatus === "saved" && <p className="settings-hint">已保存</p>}
      {pomodoroStatus === "error" && (
        <p className="settings-hint" style={{ color: "var(--color-danger-fg)" }}>
          保存失败，请重试
        </p>
      )}
    </>
  );
}
