import {
  MONITOR_INTERVAL_OPTIONS,
  MONITOR_LAYOUT_OPTIONS,
  type SystemMonitorConfig,
  type SystemMonitorDisplayMode,
  type SystemMonitorLayout,
} from "../../constants/systemMonitorConfig";
import type { MonitorSaveStatus } from "./useMonitorSettings";

type Props = {
  systemMonitorEnabled: boolean;
  autostartIds: string[];
  autostartLoaded: boolean;
  autostartError: boolean;
  onToggleAutostart: (id: string) => void;
  systemMonitorConfig: SystemMonitorConfig;
  systemMonitorStatus: MonitorSaveStatus;
  updateSystemMonitorConfig: (partial: Partial<SystemMonitorConfig>) => void;
};

/** 系统监控页签。 */
export default function MonitorSettingsPanel({
  systemMonitorEnabled,
  autostartIds,
  autostartLoaded,
  autostartError,
  onToggleAutostart,
  systemMonitorConfig,
  systemMonitorStatus,
  updateSystemMonitorConfig,
}: Props) {
  return (
    <>
      <h2 className="settings-panel-title">系统监控</h2>
      <p className="settings-panel-desc">
        配置监控悬浮窗的数据刷新频率、显示模式与显示样式（四套样式也可以在浮窗标题栏上一键轮换）。
      </p>
      <div className="settings-item">
        <label className={`settings-checkbox-label${systemMonitorEnabled ? "" : " is-disabled"}`}>
          <input
            type="checkbox"
            checked={autostartIds.includes("system-monitor")}
            disabled={!autostartLoaded || !systemMonitorEnabled}
            onChange={() => onToggleAutostart("system-monitor")}
          />
          <span>启动时自动打开</span>
        </label>
        {!autostartLoaded && <span className="settings-hint">正在读取配置…</span>}
        {autostartLoaded && !systemMonitorEnabled && (
          <span className="settings-hint">该工具未启用，需先在悬浮球面板中启用</span>
        )}
        {autostartError && (
          <span className="settings-hint" style={{ color: "var(--color-danger-fg)" }}>
            设置失败
          </span>
        )}
      </div>
      <div className="settings-item settings-row">
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-monitor-interval">
            刷新间隔
          </label>
          <select
            id="settings-monitor-interval"
            value={systemMonitorConfig.intervalMs}
            onChange={(e) => updateSystemMonitorConfig({ intervalMs: Number(e.target.value) })}
            className="settings-select"
          >
            {MONITOR_INTERVAL_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
        </div>
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-monitor-display-mode">
            显示模式
          </label>
          <select
            id="settings-monitor-display-mode"
            value={systemMonitorConfig.displayMode}
            onChange={(e) =>
              updateSystemMonitorConfig({
                displayMode: e.target.value as SystemMonitorDisplayMode,
              })
            }
            className="settings-select"
          >
            <option value="full">标准</option>
            <option value="mini">迷你</option>
          </select>
        </div>
      </div>
      {/* 显示样式：只在标准模式下生效（mini 是固定形态）。也可以直接点浮窗标题栏的
          样式按钮轮换，两条路径写的是同一份配置、都会广播。 */}
      <div className="settings-item settings-row">
        <div className="settings-inline-group">
          <label className="settings-label" htmlFor="settings-monitor-layout">
            显示样式
          </label>
          <select
            id="settings-monitor-layout"
            value={systemMonitorConfig.layout}
            disabled={systemMonitorConfig.displayMode === "mini"}
            onChange={(e) =>
              updateSystemMonitorConfig({ layout: e.target.value as SystemMonitorLayout })
            }
            className="settings-select"
          >
            {MONITOR_LAYOUT_OPTIONS.map((option) => (
              <option key={option.value} value={option.value}>
                {option.label}
              </option>
            ))}
          </select>
        </div>
        <span className="settings-hint">
          {systemMonitorConfig.displayMode === "mini"
            ? "迷你模式形态固定，切回标准后生效"
            : MONITOR_LAYOUT_OPTIONS.find((option) => option.value === systemMonitorConfig.layout)
                ?.hint}
        </span>
      </div>
      {systemMonitorStatus === "saved" && <p className="settings-hint">已保存</p>}
      {systemMonitorStatus === "error" && (
        <p className="settings-hint" style={{ color: "var(--color-danger-fg)" }}>
          保存失败，请重试
        </p>
      )}
    </>
  );
}
