import { memo, useMemo } from "react";

/**
 * 曲线固定代表的时间窗：无论哪个刷新档位，横轴整宽都约等于「最近 1 分钟」。
 *
 * 攒满时首尾两点相隔 `(capacity − 1) × interval`：1 秒档 59 秒、2 秒档 58 秒、5 秒档 55 秒
 * —— 比整窗少一个间隔，缺的那一个间隔由"下一个还没来的采样"占着。
 */
export const MONITOR_WINDOW_MS = 60_000;

/** 1 秒档下的环形缓冲容量（采样点数）= 时间窗 ÷ 1 秒；视口宽度按它取，1 秒档的步长正好是 1 */
export const MONITOR_HISTORY_LEN = 60;

/**
 * 固定时间窗下，某个刷新间隔能放下多少个采样点。
 *
 * 横轴按**时间**画而不是按点数画：1 秒档 60 点、2 秒档 30 点、5 秒档 12 点，
 * 三档的曲线跨度都在 1 分钟以内（59 / 58 / 55 秒）。若固定保留 60 个点，5 秒档会变成
 * 5 分钟，而界面上没有时间刻度，5 分钟前的缓慢爬升会被看成刚刚的尖峰。
 */
export function monitorHistoryLen(intervalMs: number): number {
  // 与后端同一口径（`MonitorState::set_interval` 把间隔夹到 ≥200ms）；脏值回退到 1 秒档
  const safe = Number.isFinite(intervalMs) && intervalMs > 0 ? Math.max(intervalMs, 200) : 1000;
  // 少于 2 个点画不出折线
  return Math.max(2, Math.round(MONITOR_WINDOW_MS / safe));
}

/** 视口宽度（viewBox 单位）。整宽 = 一个时间窗，与采样点数无关 */
const VIEW_WIDTH = MONITOR_HISTORY_LEN - 1;

export interface SparklineProps {
  data: number[];
  /** Y 轴上限；<=0 时不画（避免除零后整条线贴顶） */
  max: number;
  /** 线条/渐变颜色，形如 `var(--color-chart-cpu)` */
  color: string;
  /** 视口高度（CSS px）。**宽度一律跟随容器**，不再写死像素值 */
  height: number;
  /**
   * 环形缓冲容量（当前刷新档位下的采样点数，见 `monitorHistoryLen`）。
   *
   * 横轴按它换算成时间：1 个采样间隔 = `VIEW_WIDTH / (capacity − 1)` 个 viewBox 单位，
   * 于是点数少时曲线只占左侧、攒满后正好铺满 —— 各档位的观感一致。
   *
   * **必填**：漏传就等于默认按 1 秒档换算，非 1 秒档的时间轴会悄悄回到「按点数画」。
   */
  capacity: number;
  /** 顶部 100% 参考线：0–100% 的指标靠它才能看出"离满还有多远" */
  baseline?: boolean;
  /** 面积渐变填充（默认开）；行式里 16px 高的细折线可以关掉，免得糊成一片 */
  fill?: boolean;
  className?: string;
}

let gradientSeq = 0;

/**
 * 0 依赖的迷你折线。
 *
 * 宽度用 `width: 100%` + `viewBox` + `preserveAspectRatio="none"` 拉伸，配合
 * `vector-effect="non-scaling-stroke"` 让线宽保持 1.5 屏幕像素 —— 于是窗口改宽、
 * 换成 340 宽的双列宫格样式时都不需要改任何 JS 常量。
 * （旧实现把宽度写死 264，而可用宽度是 278，右侧永远空 14px，曲线像"没画完"。）
 */
function SparklineBase({
  data,
  max,
  color,
  height,
  capacity,
  baseline = false,
  fill = true,
  className,
}: SparklineProps) {
  const { points, areaPath, gradientId } = useMemo(() => {
    const id = `spark-g${(gradientSeq += 1)}`;
    if (data.length < 2 || max <= 0) {
      return { points: "", areaPath: "", gradientId: id };
    }
    // 1 个采样间隔占多少 viewBox 单位：攒满时最后一个点正好落在右边缘
    const step = VIEW_WIDTH / Math.max(1, capacity - 1);
    const coords = data.map((value, index) => {
      const x = index * step;
      const y = height - Math.min(Math.max(value, 0) / max, 1) * height;
      return `${x.toFixed(2)},${y.toFixed(2)}`;
    });
    const lastX = ((data.length - 1) * step).toFixed(2);
    return {
      points: coords.join(" "),
      areaPath: `M0,${height} L ${coords.join(" L ")} L${lastX},${height} Z`,
      gradientId: id,
    };
  }, [data, max, height, capacity]);

  return (
    <svg
      className={`monitor-spark${className ? ` ${className}` : ""}`}
      width="100%"
      height={height}
      viewBox={`0 0 ${VIEW_WIDTH} ${height}`}
      preserveAspectRatio="none"
      aria-hidden
      focusable="false"
    >
      {points ? (
        <>
          {fill && (
            <>
              <defs>
                <linearGradient id={gradientId} x1="0" y1="0" x2="0" y2="1">
                  <stop offset="0%" style={{ stopColor: color }} stopOpacity="0.32" />
                  <stop offset="100%" style={{ stopColor: color }} stopOpacity="0" />
                </linearGradient>
              </defs>
              <path d={areaPath} fill={`url(#${gradientId})`} />
            </>
          )}
          {baseline && (
            <line
              x1="0"
              y1="0.5"
              x2={VIEW_WIDTH}
              y2="0.5"
              stroke="var(--color-border-strong)"
              strokeWidth="1"
              strokeDasharray="3 3"
              vectorEffect="non-scaling-stroke"
            />
          )}
          <polyline
            points={points}
            fill="none"
            style={{ stroke: color }}
            strokeWidth="1.5"
            strokeLinejoin="round"
            strokeLinecap="round"
            vectorEffect="non-scaling-stroke"
          />
        </>
      ) : null}
    </svg>
  );
}

export const Sparkline = memo(SparklineBase);
