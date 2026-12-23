//! 系统监控：常驻悬浮显示 CPU/内存/网络/磁盘/电池实时状态。
//!
//! MonitorState 作为 Tauri managed state。
//! 采集线程（std::thread::spawn + sleep）周期性采集系统指标，
//! 通过 `app.emit("monitor-stats", payload)` 推送给前端 listen 订阅。
//! 采集线程随监控窗口开关启停（开窗 start / 关窗 stop）。
//!
//! 指标来源：
//! - CPU 使用率/频率、内存、网络、磁盘：sysinfo 0.32
//! - 磁盘 I/O、GPU：windows-rs PDH 性能计数器（零额外依赖）
//! - 电池：windows-rs GetSystemPowerStatus（零额外依赖，仅需 Win32_System_Power feature）
//!
//! GPU 采集说明：通过 PDH 性能计数器跨厂商（NVIDIA/AMD/Intel）统一取数，无需 nvml-wrapper。
//! - 使用率：`\GPU Engine(*)\Utilization Percentage` 各 `engtype_*` 实例之和，反映了各引擎
//!   聚合负载（会排除 `pid_*` 进程级实例避免重复计数）；多引擎可能合计超 100，钳制到 100。
//! - 显存：`\GPU Adapter Memory(*)\Dedicated Usage` / `Dedicated Limit` 的 `physical_*` 实例，
//!   分别为专用显存已用/总量（字节）。
//! 采集前先对 uncounted 采样一次（PDH 基于两次采集差值），随后与主循环同一节奏采集。
//!
//! 已知限制（首版不做，列后续增强）：
//! - CPU 核心温度：Windows 上 MSAcpi_ThermalZoneTemperature 多数机器不可用且非核温

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sysinfo::{DiskKind, Disks, Networks, System};
use tauri::{Emitter, Manager};
/// 推送到前端的 monitor-stats 事件 payload
#[derive(serde::Serialize, Clone)]
pub struct MonitorStats {
    /// 采集时刻（epoch 毫秒），前端可对齐/丢弃过期帧
    pub timestamp_ms: u64,
    /// 配置的采集间隔（毫秒），与 `elapsed_ms` 对照可看出采集本身耗时
    pub interval_ms: u64,
    /// 距上次网络采样的真实间隔（毫秒）。采集本身有耗时，且切档后首帧仍跨越旧间隔，
    /// 速率用配置间隔换算会偏高，故实测间隔随 payload 下发以便核对。
    pub elapsed_ms: u64,
    /// 系统开机时长（秒）
    pub uptime_secs: u64,
    // CPU
    /// CPU 总使用率 0-100
    pub cpu_usage_total: f64,
    /// 各逻辑核使用率 0-100
    pub cpu_usage_per_core: Vec<f64>,
    /// 各逻辑核当前频率（MHz）
    pub cpu_freq_mhz: Vec<u64>,
    // 内存（字节）
    pub mem_used: u64,
    pub mem_total: u64,
    pub mem_available: u64,
    // 网络（仅活跃接口，sysinfo 已过滤 loopback/断开/无 MAC 的接口）
    pub net: Vec<NetInterfaceStat>,
    // 磁盘
    pub disks: Vec<DiskStat>,
    /// 所有物理磁盘的聚合读写速度。PDH 不可用或首个样本尚未就绪时为 None。
    pub disk_io: Option<DiskIoStat>,
    // GPU
    /// 显卡负载（PDH 跨厂商采集）。无 GPU 或采集不可用时 has_gpu 为 false。
    pub gpu: GpuStat,
    // 电池
    pub battery: BatteryStat,
}

#[derive(serde::Serialize, Clone)]
pub struct NetInterfaceStat {
    pub name: String,
    /// 接收速率 bytes/s（累计增量÷间隔）
    pub rx_rate: f64,
    /// 发送速率 bytes/s
    pub tx_rate: f64,
}

#[derive(serde::Serialize, Clone)]
pub struct DiskStat {
    /// 挂载点（如 C:\）
    pub mount_point: String,
    /// 总空间（字节）
    pub total: u64,
    /// 可用空间（字节）
    pub available: u64,
    /// "HDD" | "SSD" | "Unknown"
    pub kind: String,
}

#[derive(serde::Serialize, Clone)]
pub struct DiskIoStat {
    /// 读取速度，bytes/s
    pub read_rate: f64,
    /// 写入速度，bytes/s
    pub write_rate: f64,
}

/// 显卡负载。PDH 跨厂商采集（NVIDIA/AMD/Intel），无统一驱动版本负担。
#[derive(serde::Serialize, Clone)]
pub struct GpuStat {
    /// 是否存在可用的 GPU 负载数据
    pub has_gpu: bool,
    /// 使用率 0-100（各引擎 engtype_* 聚合，钳制到 100）
    pub usage: f64,
    /// 显存已用（字节）
    pub memory_used: u64,
    /// 显存总量（字节）
    pub memory_total: u64,
}

impl GpuStat {
    fn unavailable() -> Self {
        Self {
            has_gpu: false,
            usage: 0.0,
            memory_used: 0,
            memory_total: 0,
        }
    }
}

#[derive(serde::Serialize, Clone)]
pub struct BatteryStat {
    pub has_battery: bool,
    /// 0-100
    pub percent: u8,
    pub charging: bool,
}

#[cfg(target_os = "windows")]
#[derive(Clone, Copy)]
struct CpuTimes {
    idle: u64,
    total: u64,
}

/// 系统监控运行状态（Tauri managed state）。
/// 持有单一 sysinfo 实例（复用，避免重复分配），用 AtomicBool 控制采集线程启停。
pub struct MonitorState {
    /// 采集线程是否运行
    running: AtomicBool,
    /// 采集间隔（毫秒），运行时可改，下轮循环即生效
    interval_ms: AtomicU64,
    /// 采集代次。每次 stop 递增，使任何在跑的旧线程作废（防止 stop→start 复活旧线程）
    generation: AtomicU64,
    /// 单一 System 实例复用（System 非 Sync，必须 Mutex 包裹）
    sys: Mutex<System>,
    nets: Mutex<Networks>,
    disks: Mutex<Disks>,
    /// 上一次各接口累计收发字节，用于 diff 计算速率
    prev_net: Mutex<HashMap<String, (u64, u64)>>,
    /// 上一次系统 CPU 时间快照。Windows 上使用 GetSystemTimes 增量，避开 PDH
    /// 读取失败被 sysinfo 映射为 100% 的问题。
    #[cfg(target_os = "windows")]
    prev_cpu_times: Mutex<Option<CpuTimes>>,
}

impl Default for MonitorState {
    fn default() -> Self {
        Self {
            running: AtomicBool::new(false),
            interval_ms: AtomicU64::new(1000),
            generation: AtomicU64::new(0),
            sys: Mutex::new(System::new()),
            nets: Mutex::new(Networks::new_with_refreshed_list()),
            disks: Mutex::new(Disks::new_with_refreshed_list()),
            prev_net: Mutex::new(HashMap::new()),
            #[cfg(target_os = "windows")]
            prev_cpu_times: Mutex::new(None),
        }
    }
}

impl MonitorState {
    /// 启动采集线程（已运行则跳过）。
    /// 线程内先做两次 CPU refresh + 250ms 间隔预热（sysinfo CPU 使用率基于 diff，
    /// 首次采集返回 0），然后进入主循环周期性 emit。
    pub fn start(&self, app: &tauri::AppHandle) {
        // swap 返回旧值；若原本就为 true 说明已在运行，跳过
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        // 清空网络 diff 基线，避免新线程首次 diff 包含 stop 期间的累积增量
        if let Ok(mut prev) = self.prev_net.lock() {
            prev.clear();
        }
        #[cfg(target_os = "windows")]
        if let Ok(mut prev) = self.prev_cpu_times.lock() {
            *prev = None;
        }
        let gen = self.generation.load(Ordering::SeqCst);
        let app_handle = app.clone();
        std::thread::spawn(move || {
            let mut disk_io_sampler = DiskIoSampler::new();
            let mut gpu_sampler = GpuSampler::new();
            // PDH 采样器初始化失败时（进程级计数暂不可用/暂无数据）每隔 10s 重试：
            // 每次更新下一次重试时刻，避免在失败循环里空转。
            let mut next_sampler_retry = Instant::now() + Duration::from_secs(10);
            // 辅助：检查本线程代次是否仍有效（未被 stop 作废）
            let alive = |st: &MonitorState| {
                st.running.load(Ordering::SeqCst) && st.generation.load(Ordering::SeqCst) == gen
            };
            // 上一次读取网络计数器的时刻，网速按它与本次的实测间隔换算。
            // 线程启动首帧无基线（prev_net 已清空），速率为 0，无需参与计算。
            let mut last_net_sample: Option<Instant> = None;
            // 主循环
            while let Some(st) = app_handle.try_state::<MonitorState>() {
                if !alive(&st) {
                    break;
                }
                if Instant::now() >= next_sampler_retry
                    && (disk_io_sampler.is_none() || gpu_sampler.is_none())
                {
                    if disk_io_sampler.is_none() {
                        disk_io_sampler = DiskIoSampler::new();
                    }
                    if gpu_sampler.is_none() {
                        gpu_sampler = GpuSampler::new();
                    }
                    next_sampler_retry = Instant::now() + Duration::from_secs(10);
                }
                let interval_ms = st.interval_ms.load(Ordering::SeqCst).max(200);
                let payload = collect(
                    &st,
                    gen,
                    interval_ms,
                    &mut last_net_sample,
                    &mut disk_io_sampler,
                    &mut gpu_sampler,
                );
                // 采集期间可能已被 stop 作废：作废线程不能再推送过期帧
                if !alive(&st) {
                    break;
                }
                let _ = app_handle.emit("monitor-stats", payload);
                std::thread::sleep(std::time::Duration::from_millis(interval_ms));
            }
        });
    }

    /// 停止采集线程（递增 generation 作废在跑线程，下轮循环入口退出，
    /// 最长延迟一个 interval；同时防止 stop→start 复活旧线程）
    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
    }

    /// 设置采集间隔（毫秒），下轮循环即生效，无需重启线程
    pub fn set_interval(&self, ms: u64) {
        self.interval_ms.store(ms.max(200), Ordering::SeqCst);
    }

    /// 当前是否在采集
    #[allow(dead_code)]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

/// 采集一次系统指标快照。`last_net_sample` 为上一次读取网络计数器的时刻（首帧为 None），
/// 本次与它的差值写入 `elapsed_ms`，网速也以它为分母；`interval_ms` 是配置值，仅随 payload 下发。
fn collect(
    st: &MonitorState,
    gen: u64,
    interval_ms: u64,
    last_net_sample: &mut Option<Instant>,
    disk_io_sampler: &mut Option<DiskIoSampler>,
    gpu_sampler: &mut Option<GpuSampler>,
) -> MonitorStats {
    let uptime_secs = System::uptime();
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    #[cfg(target_os = "windows")]
    let cpu_total = windows_cpu_usage(st, gen);
    #[cfg(not(target_os = "windows"))]
    let mut cpu_total = 0.0;

    // CPU frequency + memory. Windows total usage uses GetSystemTimes above because
    // sysinfo's PDH fallback can report a failed idle counter as 100% busy.
    let (per_core, freq, mem_used, mem_total, mem_available) = match st.sys.lock() {
        Ok(mut sys) => {
            // 旧线程可能在 stop→start 之后才拿到 sys 锁：失配时放弃刷新，
            // 避免用旧代次的采样污染新线程的 CPU 基线。
            if st.generation.load(Ordering::SeqCst) != gen || !st.running.load(Ordering::SeqCst) {
                return MonitorStats {
                    timestamp_ms,
                    interval_ms,
                    elapsed_ms: 0,
                    uptime_secs,
                    cpu_usage_total: cpu_total,
                    cpu_usage_per_core: Vec::new(),
                    cpu_freq_mhz: Vec::new(),
                    mem_used: 0,
                    mem_total: 0,
                    mem_available: 0,
                    net: Vec::new(),
                    disks: Vec::new(),
                    disk_io: None,
                    gpu: GpuStat::unavailable(),
                    battery: get_battery(),
                };
            }
            // 刷新各核使用率：所有平台都需要（per-core 取自 sysinfo）。
            // Windows 上总使用率仍走 GetSystemTimes（见 windows_cpu_usage），
            // 故仅非 Windows 读取 global_cpu_usage()。
            // sysinfo 的 CPU 使用率基于两次刷新之间的差值，首次采集结果不可靠
            // （非 Windows 首次为 0，Windows 经 PDH 首次可能为 100%），下一帧起正常。
            sys.refresh_cpu_usage();
            #[cfg(not(target_os = "windows"))]
            {
                let total = sys.global_cpu_usage();
                cpu_total = if total.is_finite() { total as f64 } else { 0.0 };
            }
            sys.refresh_cpu_frequency();
            sys.refresh_memory();
            let per_core: Vec<f64> = sys
                .cpus()
                .iter()
                .map(|c| {
                    let u = c.cpu_usage();
                    if u.is_finite() {
                        u as f64
                    } else {
                        0.0
                    }
                })
                .collect();
            let freq: Vec<u64> = sys.cpus().iter().map(|c| c.frequency()).collect();
            (
                per_core,
                freq,
                sys.used_memory(),
                sys.total_memory(),
                sys.available_memory(),
            )
        }
        Err(_) => (Vec::new(), Vec::new(), 0, 0, 0),
    };

    // 网络：速率 = 累计增量 ÷ 两次读取计数器的真实间隔（非配置间隔）
    // 时间戳取在计数器读取点：间隔 = 配置间隔 + 采集耗时，切档首帧还跨着旧间隔，
    // 用配置间隔当分母会让读数偏高、切档时冒尖峰。
    let mut net_elapsed = Duration::ZERO;
    let net = match (st.nets.lock(), st.prev_net.lock()) {
        (Ok(mut nets), Ok(mut prev)) => {
            nets.refresh(); // 更新现有接口的累计值（不重新枚举）
            let sampled_at = Instant::now();
            // stop() 后旧线程可能已通过循环入口检查正在 collect：绝不能让旧线程
            // 写入共享基线，否则紧随 start 的新线程会被过期计数污染
            if st.generation.load(Ordering::SeqCst) != gen || !st.running.load(Ordering::SeqCst) {
                Vec::new()
            } else {
                let previous_sample = *last_net_sample;
                net_elapsed = previous_sample
                    .map(|previous| sampled_at.saturating_duration_since(previous))
                    .unwrap_or(Duration::ZERO);
                *last_net_sample = Some(sampled_at);
                let mut out: Vec<NetInterfaceStat> = Vec::new();
                for (name, data) in nets.list().iter() {
                    let cur_rx = data.total_received();
                    let cur_tx = data.total_transmitted();
                    let (rx_rate, tx_rate) = match (previous_sample, prev.get(name)) {
                        // 本线程首帧（或无基线）：即使共享表里残留旧值也一律发 0，
                        // 避免 elapsed 为 0 时把增量放大上千倍
                        (Some(_), Some(&(prev_rx, prev_tx))) => (
                            bytes_per_sec(cur_rx.saturating_sub(prev_rx), net_elapsed),
                            bytes_per_sec(cur_tx.saturating_sub(prev_tx), net_elapsed),
                        ),
                        _ => (0.0, 0.0),
                    };
                    prev.insert(name.clone(), (cur_rx, cur_tx));
                    out.push(NetInterfaceStat {
                        name: name.clone(),
                        rx_rate,
                        tx_rate,
                    });
                }
                out
            }
        }
        _ => Vec::new(),
    };

    // 磁盘
    let disks = match st.disks.lock() {
        Ok(mut disks) => {
            disks.refresh(); // 只刷新空间，不重建列表
            disks
                .list()
                .iter()
                .map(|d| DiskStat {
                    mount_point: d.mount_point().to_string_lossy().to_string(),
                    total: d.total_space(),
                    available: d.available_space(),
                    kind: match d.kind() {
                        DiskKind::HDD => "HDD".to_string(),
                        DiskKind::SSD => "SSD".to_string(),
                        DiskKind::Unknown(_) => "Unknown".to_string(),
                    },
                })
                .collect::<Vec<_>>()
        }
        Err(_) => Vec::new(),
    };
    let disk_io = disk_io_sampler.as_mut().and_then(DiskIoSampler::sample);

    // GPU：跨厂商 PDH 采集，失败/无 GPU 时上报 has_gpu=false
    let gpu = gpu_sampler
        .as_mut()
        .and_then(GpuSampler::sample)
        .map(|g| GpuStat {
            has_gpu: g.usage.is_some() || g.memory_total > 0,
            usage: g.usage.unwrap_or(0.0).clamp(0.0, 100.0),
            memory_used: g.memory_used,
            memory_total: g.memory_total,
        })
        .unwrap_or_else(GpuStat::unavailable);

    // 电池
    let battery = get_battery();

    MonitorStats {
        timestamp_ms,
        interval_ms,
        elapsed_ms: u64::try_from(net_elapsed.as_millis()).unwrap_or(u64::MAX),
        uptime_secs,
        cpu_usage_total: cpu_total,
        cpu_usage_per_core: per_core,
        cpu_freq_mhz: freq,
        mem_used,
        mem_total,
        mem_available,
        net,
        disks,
        disk_io,
        gpu,
        battery,
    }
}

/// 字节增量 → 速率（bytes/s）。分母用两次网络采样的实测间隔，而非配置间隔：
/// 采集本身有耗时，切档后的首帧还跨着旧间隔。间隔为 0（首帧）时按 1ms 兜底，
/// 避免除零（首帧无基线，调用方本就不会取速率）。
fn bytes_per_sec(delta: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64().max(0.001);
    delta as f64 / secs
}

/// Normalizes a PDH byte-rate reading. Invalid values are unavailable, not zero.
fn disk_io_rate(value: f64) -> Option<f64> {
    (value.is_finite() && value >= 0.0).then_some(value)
}

#[cfg(target_os = "windows")]
struct DiskIoSampler {
    query: windows::Win32::System::Performance::PDH_HQUERY,
    read_counter: windows::Win32::System::Performance::PDH_HCOUNTER,
    write_counter: windows::Win32::System::Performance::PDH_HCOUNTER,
}

#[cfg(target_os = "windows")]
impl DiskIoSampler {
    fn new() -> Option<Self> {
        use windows::core::PCWSTR;
        use windows::Win32::System::Performance::{
            PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhOpenQueryW, PDH_HCOUNTER,
            PDH_HQUERY,
        };

        let mut query = PDH_HQUERY::default();
        if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) } != 0 {
            return None;
        }
        let mut read_counter = PDH_HCOUNTER::default();
        let mut write_counter = PDH_HCOUNTER::default();
        let add_counter = |path: &str, counter: &mut PDH_HCOUNTER| {
            let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                PdhAddEnglishCounterW(query, PCWSTR::from_raw(wide.as_ptr()), 0, counter) == 0
            }
        };
        if !add_counter(
            r"\PhysicalDisk(_Total)\Disk Read Bytes/sec",
            &mut read_counter,
        ) || !add_counter(
            r"\PhysicalDisk(_Total)\Disk Write Bytes/sec",
            &mut write_counter,
        ) || unsafe { PdhCollectQueryData(query) } != 0
        {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            return None;
        }
        Some(Self {
            query,
            read_counter,
            write_counter,
        })
    }

    fn sample(&mut self) -> Option<DiskIoStat> {
        use windows::Win32::System::Performance::PdhCollectQueryData;

        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return None;
        }
        let read_rate = read_pdh_rate(self.read_counter)?;
        let write_rate = read_pdh_rate(self.write_counter)?;
        Some(DiskIoStat {
            read_rate,
            write_rate,
        })
    }
}

#[cfg(target_os = "windows")]
fn read_pdh_rate(counter: windows::Win32::System::Performance::PDH_HCOUNTER) -> Option<f64> {
    use windows::Win32::System::Performance::{
        PdhGetFormattedCounterValue, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA,
        PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE,
    };

    let mut value = PDH_FMT_COUNTERVALUE::default();
    if unsafe { PdhGetFormattedCounterValue(counter, PDH_FMT_DOUBLE, None, &mut value) } != 0
        || !matches!(value.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
    {
        return None;
    }
    disk_io_rate(unsafe { value.Anonymous.doubleValue })
}

#[cfg(target_os = "windows")]
impl Drop for DiskIoSampler {
    fn drop(&mut self) {
        use windows::Win32::System::Performance::PdhCloseQuery;

        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

/// 一次 GPU 采集结果（值均已通过 PDH 格式化）
#[cfg(target_os = "windows")]
struct GpuSampled {
    /// 使用率，引擎聚合负载；采集不可用时为 None
    usage: Option<f64>,
    /// 显存已用（字节）
    memory_used: u64,
    /// 显存总量（字节）
    memory_total: u64,
}

/// 跨厂商 GPU 采样器（PDH 性能计数器）。
/// - 使用率：`\GPU Engine(*)\Utilization Percentage`，取 `engtype_*`（引擎聚合）实例之和，
///   排除 `pid_*`（进程级）实例以免重复计数。
/// - 显存：`\GPU Adapter Memory(*)\Dedicated Usage` / `Dedicated Limit`，取 `physical_*`
///   （物理适配器）实例之和，忽略进程级实例。
#[cfg(target_os = "windows")]
struct GpuSampler {
    query: windows::Win32::System::Performance::PDH_HQUERY,
    util_counter: windows::Win32::System::Performance::PDH_HCOUNTER,
    mem_usage_counter: windows::Win32::System::Performance::PDH_HCOUNTER,
    mem_limit_counter: windows::Win32::System::Performance::PDH_HCOUNTER,
}

#[cfg(target_os = "windows")]
impl GpuSampler {
    fn new() -> Option<Self> {
        use windows::core::PCWSTR;
        use windows::Win32::System::Performance::{
            PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhOpenQueryW, PDH_HCOUNTER,
            PDH_HQUERY,
        };

        let mut query = PDH_HQUERY::default();
        if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) } != 0 {
            return None;
        }
        let mut util = PDH_HCOUNTER::default();
        let mut mem_usage = PDH_HCOUNTER::default();
        let mut mem_limit = PDH_HCOUNTER::default();
        let ok = |path: &str, counter: &mut PDH_HCOUNTER| {
            let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                PdhAddEnglishCounterW(query, PCWSTR::from_raw(wide.as_ptr()), 0, counter) == 0
            }
        };
        if !ok(r"\GPU Engine(*)\Utilization Percentage", &mut util)
            || !ok(r"\GPU Adapter Memory(*)\Dedicated Usage", &mut mem_usage)
            || !ok(r"\GPU Adapter Memory(*)\Dedicated Limit", &mut mem_limit)
            || unsafe { PdhCollectQueryData(query) } != 0
        {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            return None;
        }
        Some(Self {
            query,
            util_counter: util,
            mem_usage_counter: mem_usage,
            mem_limit_counter: mem_limit,
        })
    }

    fn sample(&mut self) -> Option<GpuSampled> {
        use windows::Win32::System::Performance::PdhCollectQueryData;

        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return None;
        }
        // 使用率与显存独立容错：任一计数器瞬时无实例时，不拖累另一项，
        // 以免空闲 GPU 因 util 暂无实例而丢失可用的显存数据。
        let util = pdh_counter_doubles(self.util_counter);
        let mem_usage = pdh_counter_doubles(self.mem_usage_counter);
        let mem_limit = pdh_counter_doubles(self.mem_limit_counter);
        Some(GpuSampled {
            usage: util.and_then(|v| gpu_aggregate(&v, true, "engtype_")),
            memory_used: mem_usage
                .and_then(|v| gpu_aggregate(&v, true, "physical_"))
                .unwrap_or(0.0) as u64,
            memory_total: mem_limit
                .and_then(|v| gpu_aggregate(&v, true, "physical_"))
                .unwrap_or(0.0) as u64,
        })
    }
}

#[cfg(target_os = "windows")]
impl Drop for GpuSampler {
    fn drop(&mut self) {
        use windows::Win32::System::Performance::PdhCloseQuery;

        unsafe {
            let _ = PdhCloseQuery(self.query);
        }
    }
}

/// 读取一个通配符计数器所有实例的 double 值，返回 (实例名, 值) 列表。
/// 首次调用探测缓冲区大小（返回 PDH_MORE_DATA 说明存在实例），二次调用取数。
#[cfg(target_os = "windows")]
fn pdh_counter_doubles(
    counter: windows::Win32::System::Performance::PDH_HCOUNTER,
) -> Option<Vec<(String, f64)>> {
    use windows::Win32::System::Performance::{
        PdhGetFormattedCounterArrayW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA,
        PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA,
    };

    let mut buf_size: u32 = 0;
    let mut buf_count: u32 = 0;
    let mut ret = unsafe {
        PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut buf_size, &mut buf_count, None)
    };
    if ret != PDH_MORE_DATA || buf_count == 0 {
        return None;
    }
    let mut items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); buf_count as usize];
    ret = unsafe {
        PdhGetFormattedCounterArrayW(
            counter,
            PDH_FMT_DOUBLE,
            &mut buf_size,
            &mut buf_count,
            Some(items.as_mut_ptr()),
        )
    };
    if ret != 0 {
        return None;
    }
    items.truncate(buf_count as usize);

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        // 仅接纳有效状态且数值有限的实例，规避 NaN 与 PDH_NO_DATA
        if !matches!(
            item.FmtValue.CStatus,
            PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA
        ) {
            continue;
        }
        let value = unsafe { item.FmtValue.Anonymous.doubleValue };
        if !value.is_finite() {
            continue;
        }
        // PWSTR 实例名转 String；正常应为 ASCII（engtype_/physical_/pid_ 等）
        let name = unsafe { item.szName.to_string().unwrap_or_default() };
        out.push((name, value));
    }
    Some(out)
}

/// 对实例列表按命名规则聚合求和。`exclude_pid` 排除进程级实例（`pid_` 前缀），
/// `prefix` 非空时仅纳入以该前缀开头的实例。无匹配实例时返回 None。
#[cfg(target_os = "windows")]
fn gpu_aggregate(items: &[(String, f64)], exclude_pid: bool, prefix: &str) -> Option<f64> {
    let mut sum = 0.0;
    let mut any = false;
    for (name, value) in items {
        if exclude_pid && name.contains("pid_") {
            continue;
        }
        if !prefix.is_empty() && !name.starts_with(prefix) {
            continue;
        }
        sum += value;
        any = true;
    }
    any.then_some(sum)
}

#[cfg(not(target_os = "windows"))]
struct DiskIoSampler;

#[cfg(not(target_os = "windows"))]
impl DiskIoSampler {
    fn new() -> Option<Self> {
        None
    }

    fn sample(&mut self) -> Option<DiskIoStat> {
        None
    }
}

#[cfg(not(target_os = "windows"))]
struct GpuSampler;

#[cfg(not(target_os = "windows"))]
struct GpuSampled;

#[cfg(not(target_os = "windows"))]
impl GpuSampler {
    fn new() -> Option<Self> {
        None
    }

    fn sample(&mut self) -> Option<GpuSampled> {
        None
    }
}

/// Calculates total CPU usage from cumulative system times. Kernel time includes idle
/// time on Windows, so only `total - idle` represents busy CPU time.
#[cfg(target_os = "windows")]
fn cpu_usage_from_times(previous: CpuTimes, current: CpuTimes) -> Option<f64> {
    let total_delta = current.total.checked_sub(previous.total)?;
    let idle_delta = current.idle.checked_sub(previous.idle)?;
    if total_delta == 0 {
        return None;
    }
    let busy_delta = total_delta.saturating_sub(idle_delta.min(total_delta));
    Some((busy_delta as f64 * 100.0 / total_delta as f64).clamp(0.0, 100.0))
}

#[cfg(target_os = "windows")]
fn windows_cpu_usage(st: &MonitorState, gen: u64) -> f64 {
    let current = match read_windows_cpu_times() {
        Some(times) => times,
        None => return 0.0,
    };
    let mut previous = match st.prev_cpu_times.lock() {
        Ok(previous) => previous,
        Err(_) => return 0.0,
    };
    // 持锁后再校验代次：stop→start 已清空基线时，旧线程绝不能把过期计数写回去
    if st.generation.load(Ordering::SeqCst) != gen || !st.running.load(Ordering::SeqCst) {
        return 0.0;
    }
    let usage = previous.and_then(|times| cpu_usage_from_times(times, current));
    *previous = Some(current);
    usage.unwrap_or(0.0)
}

#[cfg(target_os = "windows")]
fn read_windows_cpu_times() -> Option<CpuTimes> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;

    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()?;
    }
    let filetime_to_u64 =
        |value: FILETIME| ((value.dwHighDateTime as u64) << 32) | value.dwLowDateTime as u64;
    let idle = filetime_to_u64(idle);
    let total = filetime_to_u64(kernel).saturating_add(filetime_to_u64(user));
    Some(CpuTimes { idle, total })
}

/// 电池信息（Windows：GetSystemPowerStatus）
#[cfg(target_os = "windows")]
fn get_battery() -> BatteryStat {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    let mut s = SYSTEM_POWER_STATUS::default();
    let ok = unsafe { GetSystemPowerStatus(&mut s) }.is_ok();
    if !ok {
        return BatteryStat {
            has_battery: false,
            percent: 0,
            charging: false,
        };
    }
    // BatteryFlag：128=NoBattery，255=Unknown，其余为位组合（1高/2低/4临界/8充电）
    let no_battery = s.BatteryFlag == 128 || s.BatteryFlag == 255;
    // BatteryLifePercent 为 255 表示**未知**（并非 0%）。旧实现把它当 0% 显示，于是
    // 「BatteryFlag 可用但电量未知」的机型会一直显示「0% · 使用中」，是明确的错误读数；
    // 未知时按「无电池」处理，让前端隐藏电池区块。
    let percent_unknown = s.BatteryLifePercent == 255;
    let percent = if percent_unknown {
        0
    } else {
        s.BatteryLifePercent
    };
    // charging：BatteryFlag 第 3 位（8）表示正在充电
    let charging = !no_battery && !percent_unknown && (s.BatteryFlag & 8) != 0;
    BatteryStat {
        has_battery: !no_battery && !percent_unknown,
        percent,
        charging,
    }
}

#[cfg(not(target_os = "windows"))]
fn get_battery() -> BatteryStat {
    BatteryStat {
        has_battery: false,
        percent: 0,
        charging: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_state_default_not_running() {
        let st = MonitorState::default();
        assert!(!st.is_running());
        // 默认间隔 1000ms
        assert_eq!(st.interval_ms.load(Ordering::SeqCst), 1000);
    }

    #[test]
    fn set_interval_clamps_to_minimum() {
        let st = MonitorState::default();
        st.set_interval(0);
        assert_eq!(st.interval_ms.load(Ordering::SeqCst), 200);
        st.set_interval(50);
        assert_eq!(st.interval_ms.load(Ordering::SeqCst), 200);
        st.set_interval(200);
        assert_eq!(st.interval_ms.load(Ordering::SeqCst), 200);
        st.set_interval(5000);
        assert_eq!(st.interval_ms.load(Ordering::SeqCst), 5000);
    }

    #[test]
    fn stop_increments_generation() {
        let st = MonitorState::default();
        let g0 = st.generation.load(Ordering::SeqCst);
        st.stop();
        let g1 = st.generation.load(Ordering::SeqCst);
        assert_eq!(g1, g0 + 1);
        assert!(!st.is_running());
    }

    #[test]
    fn battery_flag_no_battery_is_128() {
        // NoBattery 常量值（来自 Win32 文档），确保判断逻辑与此一致
        // BatteryFlag=128 → 无电池；=255 → 未知（也视为无电池）
        let no_battery_flag: u8 = 128;
        let unknown_flag: u8 = 255;
        assert!(no_battery_flag == 128 || no_battery_flag == 255);
        assert!(unknown_flag == 128 || unknown_flag == 255);
    }

    #[test]
    fn battery_charging_flag_bit3() {
        // 充电位是 BatteryFlag 的 bit3（值 8）
        let charging_flag: u8 = 8;
        assert_ne!(charging_flag & 8, 0);
        let not_charging: u8 = 1; // High（>66%）但不充电
        assert_eq!(not_charging & 8, 0);
    }

    #[test]
    fn monitor_stats_struct_has_all_fields() {
        // 确保 payload 结构体能正常构造（编译期类型检查 + 字段完整）
        let stats = MonitorStats {
            timestamp_ms: 0,
            interval_ms: 1000,
            elapsed_ms: 1000,
            uptime_secs: 0,
            cpu_usage_total: 0.0,
            cpu_usage_per_core: vec![],
            cpu_freq_mhz: vec![],
            mem_used: 0,
            mem_total: 0,
            mem_available: 0,
            net: vec![],
            disks: vec![],
            disk_io: None,
            gpu: GpuStat::unavailable(),
            battery: BatteryStat {
                has_battery: false,
                percent: 0,
                charging: false,
            },
        };
        assert_eq!(stats.interval_ms, 1000);
        assert_eq!(stats.elapsed_ms, 1000);
        assert!(stats.net.is_empty());
    }

    #[test]
    fn net_interface_stat_serializes() {
        let stat = NetInterfaceStat {
            name: "eth0".to_string(),
            rx_rate: 1024.0,
            tx_rate: 512.0,
        };
        let json = serde_json::to_string(&stat).unwrap();
        assert!(json.contains("\"name\":\"eth0\""));
        assert!(json.contains("\"rx_rate\":1024.0"));
    }

    #[test]
    fn disk_stat_kind_serializes() {
        let stat = DiskStat {
            mount_point: "C:\\".to_string(),
            total: 1000,
            available: 500,
            kind: "SSD".to_string(),
        };
        let json = serde_json::to_string(&stat).unwrap();
        assert!(json.contains("\"kind\":\"SSD\""));
        assert!(json.contains("\"mount_point\":\"C:\\\\\""));
    }

    #[test]
    fn monitor_stats_no_nan_in_default() {
        // 确保默认构造的 stats 不含 NaN（serde_json 无法序列化 NaN）
        let stats = MonitorStats {
            timestamp_ms: 0,
            interval_ms: 1000,
            elapsed_ms: 1000,
            uptime_secs: 0,
            cpu_usage_total: 0.0,
            cpu_usage_per_core: vec![0.0],
            cpu_freq_mhz: vec![],
            mem_used: 0,
            mem_total: 0,
            mem_available: 0,
            net: vec![],
            disks: vec![],
            disk_io: None,
            gpu: GpuStat::unavailable(),
            battery: BatteryStat {
                has_battery: false,
                percent: 0,
                charging: false,
            },
        };
        assert!(stats.cpu_usage_total.is_finite());
        // 序列化应成功（无 NaN）
        assert!(serde_json::to_string(&stats).is_ok());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn cpu_usage_uses_busy_time_delta() {
        let previous = CpuTimes {
            idle: 300,
            total: 1_000,
        };
        let current = CpuTimes {
            idle: 1_050,
            total: 2_000,
        };
        assert_eq!(cpu_usage_from_times(previous, current), Some(25.0));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn cpu_usage_rejects_invalid_or_zero_time_windows() {
        let snapshot = CpuTimes {
            idle: 300,
            total: 1_000,
        };
        assert_eq!(cpu_usage_from_times(snapshot, snapshot), None);
        assert_eq!(
            cpu_usage_from_times(
                snapshot,
                CpuTimes {
                    idle: 200,
                    total: 900,
                },
            ),
            None,
        );
        assert_eq!(
            cpu_usage_from_times(
                snapshot,
                CpuTimes {
                    idle: 1_500,
                    total: 1_100,
                },
            ),
            Some(0.0),
        );
    }

    #[test]
    fn net_rate_uses_measured_elapsed_not_configured_interval() {
        // 1s 档实际隔了 1040ms：1000 字节应按 1040ms 而非 1000ms 换算，读数才不会偏高
        let measured = bytes_per_sec(1000, Duration::from_millis(1040));
        assert!((measured - 1000.0 / 1.04).abs() < 1e-9);
        // 切档首帧：5s 档累积的 5000 字节按真实 5000ms 换算，不会冒出 5 倍尖峰
        assert!((bytes_per_sec(5000, Duration::from_secs(5)) - 1000.0).abs() < 1e-9);
        // 首帧无基线，间隔为 0 时按 1ms 兜底，不得产生 NaN/inf
        assert!(bytes_per_sec(0, Duration::ZERO).is_finite());
    }

    #[test]
    fn disk_io_rate_rejects_invalid_values() {
        assert_eq!(disk_io_rate(1024.0), Some(1024.0));
        assert_eq!(disk_io_rate(-1.0), None);
        assert_eq!(disk_io_rate(f64::NAN), None);
        assert_eq!(disk_io_rate(f64::INFINITY), None);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn gpu_aggregate_sums_engine_instances_only() {
        // 仅汇总 engtype_* 聚合实例，排除 pid_* 进程级实例与无关项
        let items = vec![
            ("engtype_3D".to_string(), 40.0),
            ("engtype_Copy".to_string(), 20.0),
            ("pid_1234_luid_1_phys_0_engtype_3D".to_string(), 60.0),
            ("other".to_string(), 999.0),
        ];
        assert_eq!(gpu_aggregate(&items, true, "engtype_"), Some(60.0));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn gpu_aggregate_sums_physical_memory_only() {
        // 显存只汇总 physical_* 实例，排除 pid_* 进程实例
        let items = vec![
            ("physical_0".to_string(), 8_000_000_000.0),
            ("physical_1".to_string(), 2_000_000_000.0),
            ("pid_1234_phys_0".to_string(), 9_999.0),
        ];
        assert_eq!(
            gpu_aggregate(&items, true, "physical_"),
            Some(10_000_000_000.0)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn gpu_aggregate_none_when_no_match() {
        let items = vec![("pid_5_phys_0".to_string(), 10.0)];
        assert_eq!(gpu_aggregate(&items, true, "physical_"), None);
    }
}
