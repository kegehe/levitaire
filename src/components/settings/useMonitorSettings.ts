import { useCallback, useEffect, useRef, useState } from "react";
import { emit, listen } from "@tauri-apps/api/event";
import {
  DEFAULT_SYSTEM_MONITOR_CONFIG,
  fetchSystemMonitorConfig,
  normalizeSystemMonitorConfig,
  saveSystemMonitorConfig,
  type SystemMonitorConfig,
} from "../../constants/systemMonitorConfig";

export type MonitorSaveStatus = "idle" | "saved" | "error";

/** 系统监控页签的状态、懒加载、跨窗口同步与保存逻辑。 */
export function useMonitorSettings() {
  const [systemMonitorConfig, setSystemMonitorConfig] = useState<SystemMonitorConfig>(
    DEFAULT_SYSTEM_MONITOR_CONFIG,
  );
  const [systemMonitorStatus, setSystemMonitorStatus] = useState<MonitorSaveStatus>("idle");
  const systemMonitorConfigRef = useRef<SystemMonitorConfig>(DEFAULT_SYSTEM_MONITOR_CONFIG);
  const systemMonitorSaveQueueRef = useRef<Promise<void>>(Promise.resolve());
  const systemMonitorSaveVersionRef = useRef(0);

  const loadMonitorSettings = useCallback(() => {
    fetchSystemMonitorConfig()
      .then((config) => {
        if (systemMonitorSaveVersionRef.current === 0) {
          systemMonitorConfigRef.current = config;
          setSystemMonitorConfig(config);
        }
      })
      .catch(() => {});
  }, []);

  const updateSystemMonitorConfig = useCallback((partial: Partial<SystemMonitorConfig>) => {
    const previous = systemMonitorConfigRef.current;
    const next = { ...previous, ...partial };
    const version = ++systemMonitorSaveVersionRef.current;
    systemMonitorConfigRef.current = next;
    setSystemMonitorConfig(next);
    emit("levitaire-system-monitor-config-changed", next);

    const save = systemMonitorSaveQueueRef.current
      .catch(() => undefined)
      .then(() => saveSystemMonitorConfig(next));
    systemMonitorSaveQueueRef.current = save;
    void save
      .then(() => {
        if (version !== systemMonitorSaveVersionRef.current) return;
        setSystemMonitorStatus("saved");
        setTimeout(() => setSystemMonitorStatus("idle"), 1500);
      })
      .catch((err) => {
        if (version !== systemMonitorSaveVersionRef.current) return;
        console.error("Failed to save system monitor config:", err);
        systemMonitorConfigRef.current = previous;
        setSystemMonitorConfig(previous);
        emit("levitaire-system-monitor-config-changed", previous);
        setSystemMonitorStatus("error");
        setTimeout(() => setSystemMonitorStatus("idle"), 3000);
      });
  }, []);

  // 监控配置也可能在**监控浮窗**里被改（点标题栏切换「显示样式 / 迷你模式」）。本窗口只在
  // 进入该页签时读一次后端真值，若不订阅广播就会一直抱着陈旧副本 —— 之后改「刷新间隔」时
  // `saveSystemMonitorConfig` 是**整份 JSON 回写**，会把用户在浮窗里选的样式静默改回去
  // （设置页这边显示的还是旧值，用户看不到任何提示）。
  // ⚠️ 比较必须覆盖**每一个**字段：漏掉 layout 时，"只在浮窗里换了样式"会被当成自己发出的
  // 回声而跳过，随后任何一次设置页改动都会用旧样式整份回写。
  useEffect(() => {
    let disposed = false;
    const unlisten = listen<SystemMonitorConfig>(
      "levitaire-system-monitor-config-changed",
      (event) => {
        if (disposed) return;
        const incoming = normalizeSystemMonitorConfig(event.payload);
        const current = systemMonitorConfigRef.current;
        // 本窗口自己发出的广播也会回到这里：值与 ref 相同，跳过（别把乐观写入又 setState 一遍）
        if (
          incoming.intervalMs === current.intervalMs &&
          incoming.displayMode === current.displayMode &&
          incoming.layout === current.layout
        ) {
          return;
        }
        systemMonitorConfigRef.current = incoming;
        setSystemMonitorConfig(incoming);
      },
    );
    return () => {
      disposed = true;
      unlisten.then((fn) => fn()).catch(() => {});
    };
  }, []);

  return {
    systemMonitorConfig,
    systemMonitorStatus,
    loadMonitorSettings,
    updateSystemMonitorConfig,
  };
}
