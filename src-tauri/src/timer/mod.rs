//! General time tools: independently managed countdowns and stopwatches.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;

const MAX_TIMERS: usize = 8;
const MAX_DURATION_SECS: u64 = 24 * 60 * 60;
const MAX_LABEL_CHARS: usize = 60;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TimerKind {
    Countdown,
    Stopwatch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimerPayload {
    pub id: String,
    pub label: String,
    pub kind: TimerKind,
    pub duration_secs: u64,
    pub remaining_secs: u64,
    pub elapsed_secs: u64,
    pub running: bool,
    pub completed: bool,
    pub deadline_unix_ms: Option<i64>,
    pub started_unix_ms: Option<i64>,
    pub laps: Vec<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimersPayload {
    pub timers: Vec<TimerPayload>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTimerInput {
    pub kind: TimerKind,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub duration_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimerData {
    id: String,
    label: String,
    kind: TimerKind,
    duration_secs: u64,
    remaining_secs: u64,
    elapsed_secs: u64,
    running: bool,
    completed: bool,
    deadline_unix_ms: Option<i64>,
    started_unix_ms: Option<i64>,
    #[serde(default)]
    laps: Vec<u64>,
    #[serde(default)]
    last_lap_elapsed_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PersistedTimers {
    #[serde(default = "default_version")]
    version: u8,
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    timers: Vec<TimerData>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyTimer {
    duration_secs: u64,
    remaining_secs: u64,
    running: bool,
    completed: bool,
    deadline_unix_ms: Option<i64>,
}

fn default_version() -> u8 {
    3
}
struct StateData {
    next_id: u64,
    timers: Vec<TimerData>,
}
pub struct TimerState {
    data: Mutex<StateData>,
    file_path: Option<PathBuf>,
    wake: Mutex<mpsc::Sender<()>>,
    /// 启动时加载文件发现的问题。`readonly` 为 true 时原文件可能完好但读不出来，
    /// 必须拒绝写回，避免用默认计时器覆盖用户数据。
    load_error: Option<crate::utils::storage::LoadIssue>,
}

impl Default for TimerState {
    fn default() -> Self {
        let (wake, _) = mpsc::channel();
        Self {
            data: Mutex::new(StateData {
                next_id: 2,
                timers: vec![countdown("timer-1".to_string(), "倒计时".to_string(), 300)],
            }),
            file_path: None,
            wake: Mutex::new(wake),
            load_error: None,
        }
    }
}

fn countdown(id: String, label: String, duration_secs: u64) -> TimerData {
    let duration_secs = duration_secs.clamp(1, MAX_DURATION_SECS);
    TimerData {
        id,
        label,
        kind: TimerKind::Countdown,
        duration_secs,
        remaining_secs: duration_secs,
        elapsed_secs: 0,
        running: false,
        completed: false,
        deadline_unix_ms: None,
        started_unix_ms: None,
        laps: Vec::new(),
        last_lap_elapsed_secs: 0,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn clean_label(value: String, kind: TimerKind) -> String {
    let label: String = value.trim().chars().take(MAX_LABEL_CHARS).collect();
    if label.is_empty() {
        match kind {
            TimerKind::Countdown => "倒计时".to_string(),
            TimerKind::Stopwatch => "秒表".to_string(),
        }
    } else {
        label
    }
}

fn elapsed_for(data: &TimerData) -> u64 {
    if data.kind == TimerKind::Stopwatch && data.running {
        data.elapsed_secs.saturating_add(
            data.started_unix_ms
                .map(|started| ((now_ms() - started).max(0) as u64) / 1000)
                .unwrap_or(0),
        )
    } else {
        data.elapsed_secs
    }
}

fn payload(data: &TimerData) -> TimerPayload {
    TimerPayload {
        id: data.id.clone(),
        label: data.label.clone(),
        kind: data.kind,
        duration_secs: data.duration_secs,
        remaining_secs: data.remaining_secs,
        elapsed_secs: elapsed_for(data),
        running: data.running,
        completed: data.completed,
        deadline_unix_ms: data.deadline_unix_ms,
        started_unix_ms: data.started_unix_ms,
        laps: data.laps.clone(),
    }
}

/// 解析计时器文件，兼容旧的单计时器格式。
fn parse_persisted(raw: &str) -> Option<PersistedTimers> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    // 新格式以 `timers` 数组为标志，空数组也是合法状态（随后会补一张默认倒计时）。
    // 不能只看 serde 能否解析成功：PersistedTimers 的字段都有默认值，旧的单计时器
    // 对象也会被解析成「零个计时器」，那样旧格式就永远读不出来。
    if matches!(value.get("timers"), Some(timers) if timers.is_array()) {
        return serde_json::from_value::<PersistedTimers>(value).ok();
    }
    serde_json::from_value::<LegacyTimer>(value)
        .ok()
        .map(|legacy| PersistedTimers {
            version: default_version(),
            next_id: 2,
            timers: vec![TimerData {
                deadline_unix_ms: legacy.deadline_unix_ms,
                running: legacy.running,
                completed: legacy.completed,
                remaining_secs: legacy.remaining_secs,
                ..countdown(
                    "timer-1".to_string(),
                    "倒计时".to_string(),
                    legacy.duration_secs,
                )
            }],
        })
}

/// 读取计时器文件，返回解析结果与「读取失败、禁止写回」的原因。
///
/// - 文件不存在：首次使用，用默认计时器且可正常写入；
/// - 内容损坏：把原文件旁置备份后从默认值开始，允许写入；
/// - 读取失败（占用 / 权限 / IO）：原文件可能完好，返回原因并进入只读。
fn load_persisted(
    path: &Path,
) -> (
    Option<PersistedTimers>,
    Option<crate::utils::storage::LoadIssue>,
) {
    let raw = match crate::utils::storage::read_file(path, "计时器文件") {
        crate::utils::storage::ReadFile::Missing => return (None, None),
        crate::utils::storage::ReadFile::Failed { message } => {
            return (
                None,
                Some(crate::utils::storage::LoadIssue::readonly(message)),
            )
        }
        crate::utils::storage::ReadFile::Corrupt => {
            return corrupt_fallback(path, "计时器文件不是合法 UTF-8")
        }
        crate::utils::storage::ReadFile::Read(raw) => raw,
    };
    match parse_persisted(&raw) {
        Some(saved) => (Some(saved), None),
        None => corrupt_fallback(path, "invalid timer file"),
    }
}

/// 内容损坏时先把原文件旁置备份，再从默认计时器开始。
/// 备份失败时原文件仍占着原路径，必须改为只读并返回原因。
fn corrupt_fallback(
    path: &Path,
    detail: &str,
) -> (
    Option<PersistedTimers>,
    Option<crate::utils::storage::LoadIssue>,
) {
    match crate::utils::storage::backup_corrupt_file(path, "计时器文件") {
        Ok(backup) => {
            crate::utils::logger::log("timer", &format!("{detail} (backup: {})", backup.display()));
            let backup_name = backup
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| backup.display().to_string());
            (
                None,
                Some(crate::utils::storage::LoadIssue::info(format!(
                    "计时器文件内容损坏，已备份为 {backup_name}，本次从默认计时器开始；可从备份文件恢复"
                ))),
            )
        }
        Err(message) => (
            None,
            Some(crate::utils::storage::LoadIssue::readonly(message)),
        ),
    }
}

impl TimerState {
    pub fn new() -> Self {
        let dir = dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("levitaire");
        let _ = std::fs::create_dir_all(&dir);
        Self::from_path(dir.join("timer.json"))
    }

    /// 从指定路径加载；测试也走这里，确保 `new()` 的加载/只读传递逻辑被覆盖。
    fn from_path(path: PathBuf) -> Self {
        let (loaded, load_error) = load_persisted(&path);
        let state = Self {
            file_path: Some(path),
            load_error,
            ..Self::default()
        };
        if let Some(mut saved) = loaded {
            let legacy_cumulative_laps = saved.version < default_version();
            saved.timers.truncate(MAX_TIMERS);
            if saved.timers.is_empty() {
                saved
                    .timers
                    .push(countdown("timer-1".to_string(), "倒计时".to_string(), 300));
            }
            for timer in &mut saved.timers {
                timer.label = clean_label(timer.label.clone(), timer.kind);
                timer.duration_secs = timer.duration_secs.clamp(1, MAX_DURATION_SECS);
                timer.remaining_secs = timer.remaining_secs.min(MAX_DURATION_SECS);
                if legacy_cumulative_laps && timer.kind == TimerKind::Stopwatch {
                    let mut previous = 0;
                    for lap in &mut timer.laps {
                        let cumulative = *lap;
                        *lap = cumulative.saturating_sub(previous);
                        previous = cumulative;
                    }
                }
                if timer.last_lap_elapsed_secs == 0 {
                    timer.last_lap_elapsed_secs = timer.laps.iter().copied().sum();
                }
                restore_timer(timer);
                // 兼容旧版本：运行中加时只顺延 deadline、未同步满量程，恢复时保证
                // duration 至少覆盖剩余时间（且不越过 24h 上限），
                // 避免进度环在 remaining > duration 时卡在 100%。
                timer.duration_secs = timer
                    .duration_secs
                    .max(timer.remaining_secs.min(MAX_DURATION_SECS));
            }
            let mut data = state.data.lock().expect("timer state poisoned");
            data.next_id = saved.next_id.max(2);
            data.timers = saved.timers;
        }
        state
    }

    fn persist(&self, data: &StateData) {
        // 读取失败时磁盘上的原文件可能完好，写回会用默认计时器覆盖用户数据。
        // 用户主动操作会通过 `ensure_writable` 拿到明确报错；后台线程的静默保存直接跳过。
        // （损坏已备份的提示不影响写入。）
        if self
            .load_error
            .as_ref()
            .is_some_and(|issue| issue.is_readonly())
        {
            return;
        }
        let Some(path) = &self.file_path else {
            return;
        };
        let saved = PersistedTimers {
            version: default_version(),
            next_id: data.next_id,
            timers: data.timers.clone(),
        };
        if let Ok(raw) = serde_json::to_vec_pretty(&saved) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, raw).is_ok() {
                let _ = std::fs::rename(tmp, path);
            }
        }
    }

    /// 读取失败时拒绝任何写操作，并把原因交给命令层展示给用户。
    fn ensure_writable(&self) -> Result<(), String> {
        match &self.load_error {
            Some(issue) if issue.is_readonly() => Err(issue.message.clone()),
            _ => Ok(()),
        }
    }

    /// 启动时加载文件发现的问题（供前端提示）；`None` 表示正常。
    pub fn load_notice(&self) -> Option<String> {
        self.load_error.as_ref().map(|issue| issue.message.clone())
    }

    pub fn payload(&self) -> TimersPayload {
        let data = self.data.lock().expect("timer state poisoned");
        TimersPayload {
            timers: data.timers.iter().map(payload).collect(),
        }
    }

    pub fn create(&self, input: CreateTimerInput) -> Result<TimersPayload, String> {
        self.ensure_writable()?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| "计时器状态不可用".to_string())?;
        if data.timers.len() >= MAX_TIMERS {
            return Err(format!("最多只能创建 {} 个计时器", MAX_TIMERS));
        }
        let id = format!("timer-{}", data.next_id);
        data.next_id = data.next_id.saturating_add(1);
        let label = clean_label(input.label, input.kind);
        let timer = match input.kind {
            TimerKind::Countdown => countdown(id, label, input.duration_secs.max(300)),
            TimerKind::Stopwatch => TimerData {
                id,
                label,
                kind: TimerKind::Stopwatch,
                duration_secs: 0,
                remaining_secs: 0,
                elapsed_secs: 0,
                running: false,
                completed: false,
                deadline_unix_ms: None,
                started_unix_ms: None,
                laps: Vec::new(),
                last_lap_elapsed_secs: 0,
            },
        };
        data.timers.push(timer);
        self.persist(&data);
        Ok(TimersPayload {
            timers: data.timers.iter().map(payload).collect(),
        })
    }

    pub fn delete(&self, id: &str) -> Result<TimersPayload, String> {
        self.ensure_writable()?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| "计时器状态不可用".to_string())?;
        if data.timers.len() == 1 {
            return Err("请至少保留一个计时器".to_string());
        }
        let original = data.timers.len();
        data.timers.retain(|timer| timer.id != id);
        if data.timers.len() == original {
            return Err("计时器不存在".to_string());
        }
        self.persist(&data);
        Ok(TimersPayload {
            timers: data.timers.iter().map(payload).collect(),
        })
    }

    pub fn set_duration(&self, id: &str, seconds: u64) -> Result<TimersPayload, String> {
        self.with_timer(id, |timer| {
            if timer.kind != TimerKind::Countdown {
                return Err("秒表不能设置倒计时长度".to_string());
            }
            if timer.running {
                return Err("请暂停后再修改时长".to_string());
            }
            timer.duration_secs = seconds.clamp(1, MAX_DURATION_SECS);
            timer.remaining_secs = timer.duration_secs;
            timer.completed = false;
            Ok(())
        })
    }

    pub fn rename(&self, id: &str, label: String) -> Result<TimersPayload, String> {
        self.with_timer(id, |timer| {
            timer.label = clean_label(label, timer.kind);
            Ok(())
        })
    }

    pub fn add_lap(&self, id: &str) -> Result<TimersPayload, String> {
        self.with_timer(id, |timer| {
            if timer.kind != TimerKind::Stopwatch {
                return Err("只有秒表支持分段记录".to_string());
            }
            if !timer.running {
                return Err("请先开始秒表再记录分段".to_string());
            }
            if timer.laps.len() >= 99 {
                return Err("最多保留 99 条分段记录".to_string());
            }
            let elapsed = elapsed_for(timer);
            let lap = elapsed.saturating_sub(timer.last_lap_elapsed_secs);
            timer.laps.push(lap);
            timer.last_lap_elapsed_secs = elapsed;
            Ok(())
        })
    }

    pub fn start(&self, id: &str) -> Result<TimersPayload, String> {
        let result = self.with_timer(id, |timer| {
            if timer.running {
                return Ok(());
            }
            let now = now_ms();
            match timer.kind {
                TimerKind::Countdown => {
                    if timer.remaining_secs == 0 && timer.completed {
                        timer.remaining_secs = timer.duration_secs;
                        timer.completed = false;
                    }
                    timer.deadline_unix_ms =
                        Some(now.saturating_add(timer.remaining_secs as i64 * 1000));
                }
                TimerKind::Stopwatch => timer.started_unix_ms = Some(now),
            }
            timer.running = true;
            Ok(())
        });
        // 唤醒空闲的后台调度线程，使其立即转入按 500ms 周期推进倒计时。
        if result.is_ok() {
            self.knock();
        }
        result
    }

    pub fn pause(&self, id: &str) -> Result<TimersPayload, String> {
        self.with_timer(id, |timer| {
            update_running_timer(timer);
            if timer.kind == TimerKind::Stopwatch {
                timer.elapsed_secs = timer.elapsed_secs.saturating_add(
                    timer
                        .started_unix_ms
                        .map(|started| ((now_ms() - started).max(0) as u64) / 1000)
                        .unwrap_or(0),
                );
            } else if timer.remaining_secs == 0 {
                timer.completed = true;
            }
            timer.running = false;
            timer.deadline_unix_ms = None;
            timer.started_unix_ms = None;
            Ok(())
        })
    }

    pub fn reset(&self, id: &str) -> Result<TimersPayload, String> {
        self.with_timer(id, |timer| {
            timer.running = false;
            timer.completed = false;
            timer.deadline_unix_ms = None;
            timer.started_unix_ms = None;
            match timer.kind {
                TimerKind::Countdown => timer.remaining_secs = timer.duration_secs,
                TimerKind::Stopwatch => {
                    timer.elapsed_secs = 0;
                    timer.laps.clear();
                    timer.last_lap_elapsed_secs = 0;
                }
            }
            Ok(())
        })
    }

    pub fn add_seconds(&self, id: &str, seconds: u64) -> Result<TimersPayload, String> {
        self.with_timer(id, |timer| {
            if timer.kind != TimerKind::Countdown {
                return Err("只能为倒计时加时".to_string());
            }
            // 加时与满量程同步抬升：运行中顺延 deadline，其余状态直接增加剩余时间，
            // 同时让 duration_secs（进度环满量程/重置基准）等额增长，
            // 保证 remaining <= duration，避免进度环顶在 100% 或重置丢失刚加的时间。
            if timer.running {
                update_running_timer(timer);
            }
            let amount = seconds
                .clamp(1, 60 * 60)
                .min(MAX_DURATION_SECS.saturating_sub(timer.remaining_secs));
            if timer.running {
                timer.deadline_unix_ms = timer
                    .deadline_unix_ms
                    .map(|deadline| deadline.saturating_add(amount as i64 * 1000));
                update_running_timer(timer);
            } else {
                timer.remaining_secs = timer.remaining_secs.saturating_add(amount);
                timer.completed = false;
            }
            // 满量程与加时等额增长，并保证 remaining <= duration <= MAX_DURATION_SECS；
            // max 再取 min 的次序确保遗留的 over-MAX 脏状态也不会把 duration 顶出上限。
            timer.duration_secs = timer
                .duration_secs
                .saturating_add(amount)
                .max(timer.remaining_secs)
                .min(MAX_DURATION_SECS);
            Ok(())
        })
    }

    /// Pause every running timer when the tool is disabled. This preserves
    /// elapsed/remaining time while preventing hidden timers from firing alerts.
    pub fn pause_all(&self) -> TimersPayload {
        let mut data = self.data.lock().expect("timer state poisoned");
        for timer in &mut data.timers {
            if !timer.running {
                continue;
            }
            update_running_timer(timer);
            if timer.kind == TimerKind::Stopwatch {
                timer.elapsed_secs = elapsed_for(timer);
            } else if timer.remaining_secs == 0 {
                timer.completed = true;
            }
            timer.running = false;
            timer.deadline_unix_ms = None;
            timer.started_unix_ms = None;
        }
        self.persist(&data);
        TimersPayload {
            timers: data.timers.iter().map(payload).collect(),
        }
    }

    fn with_timer<F>(&self, id: &str, operation: F) -> Result<TimersPayload, String>
    where
        F: FnOnce(&mut TimerData) -> Result<(), String>,
    {
        self.ensure_writable()?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| "计时器状态不可用".to_string())?;
        let timer = data
            .timers
            .iter_mut()
            .find(|timer| timer.id == id)
            .ok_or_else(|| "计时器不存在".to_string())?;
        operation(timer)?;
        self.persist(&data);
        Ok(TimersPayload {
            timers: data.timers.iter().map(payload).collect(),
        })
    }

    /// 接收后台调度线程持有的唤醒通道发送端；启动计时后用于立即唤醒空闲线程。
    fn set_wake(&self, tx: mpsc::Sender<()>) {
        *self.wake.lock().expect("timer wake poisoned") = tx;
    }

    /// 通知后台调度线程有计时器开始运行（非阻塞，无接收端时静默）。
    fn knock(&self) {
        let _ = self.wake.lock().expect("timer wake poisoned").send(());
    }

    fn has_running(&self) -> bool {
        self.data
            .lock()
            .expect("timer state poisoned")
            .timers
            .iter()
            .any(|timer| timer.running)
    }

    fn tick(&self) -> (bool, Vec<String>) {
        self.tick_at(now_ms())
    }

    fn tick_at(&self, now: i64) -> (bool, Vec<String>) {
        let mut data = self.data.lock().expect("timer state poisoned");
        let mut changed = false;
        let mut completed = Vec::new();
        for timer in &mut data.timers {
            if !timer.running {
                continue;
            }
            let was_completed = timer.completed;
            update_running_timer_at(timer, now);
            if timer.kind == TimerKind::Countdown && timer.remaining_secs == 0 {
                timer.running = false;
                timer.completed = true;
                timer.deadline_unix_ms = None;
                if !was_completed {
                    completed.push(timer.label.clone());
                }
            }
            changed = true;
        }
        if !completed.is_empty() {
            self.persist(&data);
        }
        (changed, completed)
    }
}

fn restore_timer(timer: &mut TimerData) {
    if !timer.running {
        return;
    }
    match timer.kind {
        TimerKind::Countdown => {
            update_running_timer(timer);
            if timer.remaining_secs == 0 {
                timer.running = false;
                timer.completed = true;
                timer.deadline_unix_ms = None;
            }
        }
        TimerKind::Stopwatch => update_running_timer(timer),
    }
}

fn update_running_timer(timer: &mut TimerData) {
    update_running_timer_at(timer, now_ms());
}

fn update_running_timer_at(timer: &mut TimerData, now: i64) {
    match timer.kind {
        TimerKind::Countdown => {
            timer.remaining_secs = timer
                .deadline_unix_ms
                .map(|deadline| {
                    let remaining_ms = deadline.saturating_sub(now).max(0) as u64;
                    // 剩余秒数向上取整：仅当真正到达截止时刻才为 0，
                    // 避免最后不足 1 秒时被整除判为 0 而提前结束。
                    remaining_ms.div_ceil(1000)
                })
                .unwrap_or(timer.remaining_secs);
        }
        TimerKind::Stopwatch => {}
    }
}

pub fn start_scheduler(app: AppHandle) {
    std::thread::spawn(move || {
        // 后台调度专用的唤醒通道：空闲时阻塞等待，仅在有运行中计时器时才周期唤醒。
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        if let Some(state) = app.try_state::<TimerState>() {
            state.set_wake(wake_tx);
        }
        loop {
            // 有计时器运行时每 500ms 唤醒推进倒计时；空闲时在唤醒通道上阻塞，
            // 直到某个计时器经 start() 唤醒，期间不再轮询扫描、加锁。
            let running = app
                .try_state::<TimerState>()
                .map(|s| s.has_running())
                .unwrap_or(false);
            let wait = if running {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(60)
            };
            let _ = wake_rx.recv_timeout(wait);
            let Some(state) = app.try_state::<TimerState>() else {
                continue;
            };
            let (changed, completed) = state.tick();
            if changed {
                let _ = app.emit("timers-changed", state.payload());
            }
            if !completed.is_empty() {
                let reminders_enabled = app
                    .try_state::<crate::config::ConfigManager>()
                    .and_then(|config| config.get_timer_reminders_enabled().ok())
                    .unwrap_or(true);
                let sound_enabled = app
                    .try_state::<crate::config::ConfigManager>()
                    .and_then(|config| config.get_timer_reminder_sound().ok())
                    .map(|sound| sound != "none")
                    .unwrap_or(true);
                if reminders_enabled {
                    if sound_enabled {
                        crate::sound::play_tone();
                    }
                    for label in completed {
                        let _ = app
                            .notification()
                            .builder()
                            .title("倒计时结束")
                            .body(&label)
                            .show();
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 文件存在但读不出来（占用 / 权限 / IO）时，绝不能当成空数据继续写入：
    /// 任何保存都必须被拒绝，磁盘上的原文件保持原样。
    #[test]
    fn unreadable_file_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!(
            "levitaire-timer-unreadable-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default()
        ));
        // 用目录占位模拟「文件在、但读取失败」。
        let path = dir.join("timer.json");
        std::fs::create_dir_all(&path).unwrap();

        // 走真实构造器，确保 load_error 确实从 load_persisted 传进 state。
        let state = TimerState::from_path(path.clone());
        let reason = state
            .load_error
            .as_ref()
            .expect("读取失败必须报告原因，而不是当成空数据");
        assert!(
            reason.is_readonly(),
            "读取失败必须进入只读，而不是当成空数据"
        );
        assert!(
            reason.message.contains("读取失败"),
            "错误信息应说明读取失败: {}",
            reason.message
        );

        let error = state
            .create(CreateTimerInput {
                kind: TimerKind::Stopwatch,
                label: "测试".to_string(),
                duration_secs: 0,
            })
            .unwrap_err();
        assert!(
            error.contains("不会保存"),
            "保存应被拒绝并说明原因: {error}"
        );

        // 后台静默写盘（pause_all/tick）也必须被 persist 的守卫拦住，
        // 不能让临时文件落到磁盘上。
        state.pause_all();
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(entries.len(), 1, "只应剩下占位目录，不能写出任何文件");
        assert!(path.is_dir(), "原文件位置不能被改写或删除");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空 timers 数组是合法的新格式，不能当成损坏文件改名；
    /// 旧的单计时器对象仍要能识别。
    #[test]
    fn persisted_parser_distinguishes_empty_new_file_from_legacy_and_garbage() {
        let empty = r#"{"version":3,"nextId":2,"timers":[]}"#;
        let parsed = parse_persisted(empty).expect("合法的新格式空列表不应算损坏");
        assert!(parsed.timers.is_empty());

        let legacy = r#"{"durationSecs":60,"remainingSecs":30,"running":false,"completed":false,"deadlineUnixMs":null}"#;
        let parsed = parse_persisted(legacy).expect("旧单计时器格式仍要能读");
        assert_eq!(parsed.timers.len(), 1);
        assert_eq!(parsed.timers[0].duration_secs, 60);

        assert!(parse_persisted("{ not json").is_none());
        assert!(parse_persisted(r#"{"foo":1}"#).is_none());
    }

    #[test]
    fn default_has_one_idle_countdown() {
        let state = TimerState::default();
        let payload = state.payload();
        assert_eq!(payload.timers.len(), 1);
        assert_eq!(payload.timers[0].remaining_secs, 300);
    }
    #[test]
    fn create_supports_stopwatch_and_countdown() {
        let state = TimerState::default();
        state
            .create(CreateTimerInput {
                kind: TimerKind::Stopwatch,
                label: "Study".to_string(),
                duration_secs: 0,
            })
            .unwrap();
        let payload = state.payload();
        assert_eq!(payload.timers.len(), 2);
        assert_eq!(payload.timers[1].kind, TimerKind::Stopwatch);
    }
    #[test]
    fn countdown_reset_restores_configured_duration() {
        let state = TimerState::default();
        state.set_duration("timer-1", 42).unwrap();
        state.start("timer-1").unwrap();
        state.reset("timer-1").unwrap();
        assert_eq!(state.payload().timers[0].remaining_secs, 42);
    }
    #[test]
    fn idle_add_seconds_extends_remaining_and_full_scale() {
        let state = TimerState::default();
        state.add_seconds("timer-1", 60).unwrap();
        let timer = &state.payload().timers[0];
        assert_eq!(timer.remaining_secs, 360);
        assert_eq!(timer.duration_secs, 360);
        state.reset("timer-1").unwrap();
        assert_eq!(state.payload().timers[0].remaining_secs, 360);
    }
    #[test]
    fn adding_seconds_after_completion_then_reset_keeps_added_time() {
        let state = TimerState::default();
        {
            let mut data = state.data.lock().unwrap();
            let timer = &mut data.timers[0];
            timer.remaining_secs = 0;
            timer.completed = true;
        }
        state.add_seconds("timer-1", 60).unwrap();
        let after_add = state.payload();
        assert_eq!(after_add.timers[0].remaining_secs, 60);
        assert_eq!(after_add.timers[0].duration_secs, 360);
        state.reset("timer-1").unwrap();
        assert_eq!(state.payload().timers[0].remaining_secs, 360);
    }
    #[test]
    fn add_seconds_repairs_a_state_where_remaining_exceeded_full_scale() {
        // 旧版本“运行中加时未同步满量程”可能在暂停/加载后留下 remaining > duration 的状态，
        // 再次加时必须把满量程抬到覆盖剩余时间，否则进度环仍会卡在 100%。
        let state = TimerState::default();
        {
            let mut data = state.data.lock().unwrap();
            let timer = &mut data.timers[0];
            timer.remaining_secs = 400;
            timer.duration_secs = 300;
            timer.running = false;
            timer.completed = false;
        }
        let timer = &state.add_seconds("timer-1", 60).unwrap().timers[0];
        assert_eq!(timer.remaining_secs, 460);
        assert!(
            timer.duration_secs >= timer.remaining_secs,
            "full scale must catch up to remaining"
        );
        state.reset("timer-1").unwrap();
        assert_eq!(state.payload().timers[0].remaining_secs, 460);
    }
    #[test]
    fn add_seconds_keeps_full_scale_within_max_for_over_max_remaining() {
        // 旧版本可在已满 24h 的运行中继续加时，使 deadline 指向超过上限的剩余时间；
        // 加时绝不能把满量程顶出 MAX_DURATION_SECS。
        let state = TimerState::default();
        {
            let mut data = state.data.lock().unwrap();
            let timer = &mut data.timers[0];
            timer.remaining_secs = MAX_DURATION_SECS + 1;
            timer.duration_secs = MAX_DURATION_SECS;
            timer.running = false;
            timer.completed = false;
        }
        let timer = &state.add_seconds("timer-1", 60).unwrap().timers[0];
        assert_eq!(timer.duration_secs, MAX_DURATION_SECS);
    }
    #[test]
    fn running_add_seconds_keeps_remaining_within_full_scale() {
        let state = TimerState::default();
        state.start("timer-1").unwrap();
        let base = state.payload().timers[0].remaining_secs;
        let timer = &state.add_seconds("timer-1", 60).unwrap().timers[0];
        assert!(
            timer.remaining_secs > base,
            "remaining should grow beyond the original duration"
        );
        assert!(
            timer.remaining_secs <= timer.duration_secs,
            "remaining must never exceed the ring full scale"
        );
        assert_eq!(
            timer.duration_secs, 360,
            "full scale should grow with the deadline"
        );
        state.reset("timer-1").unwrap();
        let reset = &state.payload().timers[0];
        assert_eq!(
            reset.remaining_secs, 360,
            "reset must re-arm the extended full scale, not discard the added minute"
        );
    }
    #[test]
    fn cannot_delete_the_only_timer() {
        let state = TimerState::default();
        assert!(state.delete("timer-1").is_err());
    }
    #[test]
    fn lap_requires_a_running_stopwatch() {
        let state = TimerState::default();
        let id = state
            .create(CreateTimerInput {
                kind: TimerKind::Stopwatch,
                label: String::new(),
                duration_secs: 0,
            })
            .unwrap()
            .timers[1]
            .id
            .clone();
        assert!(state.add_lap(&id).is_err());
        state.start(&id).unwrap();
        state.add_lap(&id).unwrap();
        assert_eq!(state.payload().timers[1].laps.len(), 1);
    }
    #[test]
    fn rename_normalizes_empty_labels() {
        let state = TimerState::default();
        state.rename("timer-1", " ".to_string()).unwrap();
        assert_eq!(state.payload().timers[0].label, "倒计时");
    }

    #[test]
    fn old_cumulative_laps_convert_to_intervals() {
        let mut previous: u64 = 0;
        let mut laps: Vec<u64> = vec![10, 25, 40];
        for lap in &mut laps {
            let cumulative = *lap;
            *lap = cumulative.saturating_sub(previous);
            previous = cumulative;
        }
        assert_eq!(laps, vec![10, 15, 15]);
        assert_eq!(previous, 40);
    }

    #[test]
    fn countdown_stays_running_until_deadline_and_completes_once() {
        let state = TimerState::default();
        state.set_duration("timer-1", 60).unwrap();
        let base = 1_000_000;
        {
            let mut data = state.data.lock().unwrap();
            let timer = &mut data.timers[0];
            timer.running = true;
            timer.deadline_unix_ms = Some(base + 750);
        }

        // 距截止还有 750ms：仍在运行，剩余显示 1 秒，不触发完成。
        let (changed, completed) = state.tick_at(base);
        assert!(changed);
        assert!(completed.is_empty());
        let timer = &state.payload().timers[0];
        assert!(timer.running);
        assert_eq!(timer.remaining_secs, 1);

        // 到达截止时刻：完成并记录一次提醒，状态复位为停止。
        let (_, completed) = state.tick_at(base + 750);
        assert_eq!(completed, vec!["倒计时".to_string()]);
        let timer = &state.payload().timers[0];
        assert!(!timer.running);
        assert!(timer.completed);
        assert_eq!(timer.remaining_secs, 0);

        // 后续调度不重复触发提醒。
        let (_, completed) = state.tick_at(base + 1000);
        assert!(completed.is_empty());
    }

    #[test]
    fn pause_all_stops_running_timers() {
        let state = TimerState::default();
        state.start("timer-1").unwrap();
        let payload = state.pause_all();
        assert!(!payload.timers[0].running);
        assert!(payload.timers[0].deadline_unix_ms.is_none());
    }
}
