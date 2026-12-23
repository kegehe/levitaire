//! 录屏模块：GIF / 视频录制引擎。
//! 流式 GIF 编码（边录边写 GifEncoder），内存峰值仅单帧 + 输出缓冲。
//! 视频录制通过 ffmpeg 子进程 pipe 编码 MP4。

pub mod indicator;
pub mod video_encoder;
pub mod window_detect;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use tauri::{Emitter, Manager};

const MAX_GIF_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

struct LimitedVecWriter {
    data: Vec<u8>,
    limit: usize,
}

impl LimitedVecWriter {
    fn new(limit: usize) -> Self {
        Self {
            data: Vec::new(),
            limit,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.data
    }
}

impl std::io::Write for LimitedVecWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next_len = self.data.len().checked_add(buf.len()).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::WriteZero, "GIF 输出大小溢出")
        })?;
        if next_len > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "GIF 输出超过大小上限",
            ));
        }
        self.data.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ─── 录制模式 ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum RecordMode {
    Gif,
    Video,
}

// ─── 录制区域（物理坐标） ──────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct RecordRegion {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

// ─── 编码完成的结果 ───────────────────────────────────────────────

#[derive(Debug)]
#[allow(dead_code)]
pub struct RecordResult {
    pub data: Vec<u8>,
    pub base64: String,
    pub file_path: Option<String>,
    pub frame_count: u32,
    pub width: u32,
    pub height: u32,
    pub mode: RecordMode,
}

// ─── 临时文件 ────────────────────────────────────────────────────

/// 录屏临时根目录：`%TEMP%\levitaire-recording`。
///
/// 每次进程启动在它下面建一个 `session-<pid>-<时间戳>` 子目录，视频成片写在会话
/// 目录里，保存时再复制到用户选择的位置（避免大体积 MP4 走 IPC/base64）。
/// 结果被丢弃（关闭预览、重新录制）时由 `RecordingState::clear_result` 删除；
/// 「保存后直接退出」「预览未关就退出」和崩溃留下的文件由启动/退出清理负责。
pub fn temp_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("levitaire-recording")
}

/// 会话锁文件名。会话目录里持有它（独占）表示该实例仍在运行。
const SESSION_LOCK_FILE: &str = ".session.lock";

/// 当前进程的会话目录，首次调用时确定，之后不变。
///
/// 每个进程独立目录：即使单实例插件漏判导致两个实例并存，清理也只按会话隔离，
/// 不会删掉另一个实例正在预览的成片。
pub fn session_dir() -> &'static std::path::Path {
    static SESSION_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    SESSION_DIR.get_or_init(|| {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or_default();
        temp_dir().join(format!("session-{}-{}", std::process::id(), stamp))
    })
}

/// 当前进程持有的会话锁。持锁期间其它实例的启动清理会跳过本会话目录。
static SESSION_LOCK: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// 应用启动时调用：建立会话目录与锁，并清理已结束会话留下的临时文件。
pub fn init_temp_session() {
    let dir = session_dir();
    let _ = std::fs::create_dir_all(dir);
    let lock = open_session_lock(&dir.join(SESSION_LOCK_FILE));
    if lock.is_none() {
        // 锁建不出来时本会话目录没有「存活」标记，其它实例的清理可能误删它。
        crate::utils::logger::log(
            "recording",
            "无法创建录屏会话锁，本会话的临时文件可能被其它实例清理",
        );
    }
    if let Ok(mut guard) = SESSION_LOCK.lock() {
        *guard = lock;
    }
    if !cleanup_other_sessions() {
        crate::utils::logger::log("recording", "部分录屏临时文件清理未完成，下次启动会重试");
    }
}

/// 应用退出时调用：清理本会话的临时文件。
pub fn cleanup_temp_files() {
    // 先释放锁再删目录：持锁时其它实例会把本目录判定为「仍在运行」而跳过。
    if let Ok(mut guard) = SESSION_LOCK.lock() {
        guard.take();
    }
    if !remove_session_dir(session_dir()) {
        crate::utils::logger::log(
            "recording",
            "录屏临时文件清理未完成（可能被占用），下次启动时会重试",
        );
    }
    // 目录空了就一并删掉；还有其它会话目录时 remove_dir 会自然失败。
    // 根目录是链接时不动它（与清理时「不碰重解析点」的规则保持一致）。
    if let Ok(meta) = std::fs::symlink_metadata(temp_dir()) {
        if !is_reparse_point(&meta) {
            let _ = std::fs::remove_dir(temp_dir());
        }
    }
}

fn cleanup_other_sessions() -> bool {
    cleanup_sessions_under(&temp_dir(), session_dir())
}

/// 删除 `base` 下不属于 `own`、且没有存活会话持锁的内容。
fn cleanup_sessions_under(base: &std::path::Path, own: &std::path::Path) -> bool {
    // 根目录本身是链接时 `read_dir` 会跟过去 —— 那时删除的是链接指向的真实目录内容。
    match std::fs::symlink_metadata(base) {
        Ok(meta) if is_reparse_point(&meta) => return false,
        Ok(_) => {}
        // 目录不存在：没有可清理的东西。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        // 读不出属性（权限等）不能当成已清理。
        Err(_) => return false,
    }
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    let mut all_removed = true;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            // 枚举本身失败（句柄/权限）：不能当作已清理。
            Err(_) => {
                all_removed = false;
                continue;
            }
        };
        let path = entry.path();
        if path.as_path() == own {
            continue;
        }
        let removed = match std::fs::symlink_metadata(&path) {
            // 链接/联接点：只删链接本身，绝不跟进去删目标内容。目录链接在 Windows
            // 上必须用 `remove_dir`（`remove_file` 删不掉目录链接）。
            Ok(meta) if is_reparse_point(&meta) => {
                is_gone(std::fs::remove_file(&path)) || is_gone(std::fs::remove_dir(&path))
            }
            Ok(meta) if meta.is_dir() => {
                // 会话目录：锁被占用说明该实例仍在运行，跳过。
                if session_lock_is_held(&path.join(SESSION_LOCK_FILE)) {
                    continue;
                }
                is_gone(std::fs::remove_dir_all(&path))
            }
            // 旧版本直接放在根目录里的散落文件
            Ok(_) => is_gone(std::fs::remove_file(&path)),
            // 列举之后被别处删掉（杀毒/清理工具）不算失败。
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
        all_removed &= removed;
    }
    all_removed
}

fn remove_session_dir(dir: &std::path::Path) -> bool {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if is_reparse_point(&meta) => false,
        Ok(meta) if meta.is_dir() => is_gone(std::fs::remove_dir_all(dir)),
        Ok(_) => is_gone(std::fs::remove_file(dir)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// 打开并独占持有会话锁；失败返回 `None`。
#[cfg(windows)]
fn open_session_lock(path: &std::path::Path) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;

    // share_mode(0)：不共享，另一个实例尝试打开时会得到共享冲突。
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(0)
        .open(path)
        .ok()
}

#[cfg(not(windows))]
fn open_session_lock(path: &std::path::Path) -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()
}

/// 会话锁是否被其它进程持有。
#[cfg(windows)]
fn session_lock_is_held(lock_path: &std::path::Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;

    match std::fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(lock_path)
    {
        // 能独占打开 → 没有进程持锁。
        Ok(_) => false,
        // 没有锁文件（会话在创建锁之前就结束了）→ 当作已结束。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        // 共享冲突/权限问题：保守地当作仍在运行，不删。
        Err(_) => true,
    }
}

#[cfg(not(windows))]
fn session_lock_is_held(_lock_path: &std::path::Path) -> bool {
    false
}

/// 删除结果按「路径已不存在」计成功（并发删除不应让本次清理报告失败）。
fn is_gone(result: std::io::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        let file_type = meta.file_type();
        file_type.is_symlink() || file_type.is_symlink_dir()
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

// ─── overlay 窗口截屏辅助 ─────────────────────────────────────────
// 录制期间排除 overlay UI 的方案：前端将选区框的 border 改为 outline（向外延伸），
// outline 在遮罩区域内（录制区域外），BitBlt 不会截到。遮罩和控制面板本身也
// 在录制区域外。因此后端无需干预，直接截屏即可。

// ─── 录制状态（Tauri managed state） ──────────────────────────────

#[derive(Default)]
pub struct RecordingState {
    lifecycle: Mutex<()>,
    /// 录制是否进行中
    running: AtomicBool,
    /// Recording has stopped, but its encoder is still producing output.
    finishing: AtomicBool,
    /// 是否暂停
    paused: AtomicBool,
    /// 停止后编码阶段是否被用户取消
    cancel_requested: AtomicBool,
    /// 录制代次（stop 时递增，使旧线程作废）
    generation: AtomicU64,
    /// 录制模式
    mode: Mutex<Option<RecordMode>>,
    /// 录制区域
    region: Mutex<Option<RecordRegion>>,
    /// 帧率
    fps: AtomicU32,
    /// 最大录制时长（秒）
    max_duration_sec: AtomicU32,
    /// 已捕获帧数
    frame_count: AtomicU64,
    /// 录制开始时间
    start_time: Mutex<Option<Instant>>,
    /// 暂停累计时间
    paused_duration: Mutex<Duration>,
    /// 暂停开始时刻
    pause_start: Mutex<Option<Instant>>,
    /// 编码完成的数据
    result: Mutex<Option<RecordResult>>,
}

impl RecordingState {
    /// 开始录制
    pub fn start(
        &self,
        app: &tauri::AppHandle,
        region: RecordRegion,
        mode: RecordMode,
        fps: u32,
        max_duration_sec: u32,
    ) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().map_err(|e| e.to_string())?;
        if self.finishing.load(Ordering::SeqCst)
            || self
                .running
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Err("录制已在进行中".into());
        }

        *self.region.lock().map_err(|e| e.to_string())? = Some(region);
        *self.mode.lock().map_err(|e| e.to_string())? = Some(mode);
        self.fps.store(fps, Ordering::SeqCst);
        self.max_duration_sec
            .store(max_duration_sec, Ordering::SeqCst);
        self.frame_count.store(0, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        self.finishing.store(false, Ordering::SeqCst);
        self.cancel_requested.store(false, Ordering::SeqCst);
        *self.start_time.lock().map_err(|e| e.to_string())? = Some(Instant::now());
        *self.paused_duration.lock().map_err(|e| e.to_string())? = Duration::ZERO;
        *self.pause_start.lock().map_err(|e| e.to_string())? = None;

        self.clear_result()?;

        let gen = self
            .generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        let app_handle = app.clone();

        match mode {
            RecordMode::Gif => {
                std::thread::spawn(move || {
                    gif_recording_loop(app_handle, gen);
                });
            }
            RecordMode::Video => {
                std::thread::spawn(move || {
                    video_recording_loop(app_handle, gen);
                });
            }
        }

        Ok(())
    }

    /// 暂停录制
    pub fn pause(&self) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().map_err(|e| e.to_string())?;
        if !self.running.load(Ordering::SeqCst) {
            return Err("未在录制中".into());
        }
        if self.paused.load(Ordering::SeqCst) {
            return Ok(()); // 已暂停，幂等
        }
        // 持有 pause_start 锁直到 paused 置位，保证 elapsed_ms 看到的
        // paused 与 pause_start 始终一致。
        let mut pause_start = self.pause_start.lock().map_err(|e| e.to_string())?;
        *pause_start = Some(Instant::now());
        self.paused.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// 恢复录制
    pub fn resume(&self) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().map_err(|e| e.to_string())?;
        if !self.running.load(Ordering::SeqCst) {
            return Err("未在录制中".into());
        }
        if !self.paused.load(Ordering::SeqCst) {
            return Ok(()); // 未暂停，幂等
        }
        // 持有 pause_start 锁直到累计完成并清除 paused，避免 elapsed_ms
        // 在中间状态读到 paused=true 且 pause_start=None 而漏扣暂停时间。
        let mut pause_start = self.pause_start.lock().map_err(|e| e.to_string())?;
        if let Some(ps) = pause_start.take() {
            *self.paused_duration.lock().map_err(|e| e.to_string())? += ps.elapsed();
        }
        self.paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// 停止录制（编码完成后产生结果）
    pub fn stop(&self) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().map_err(|e| e.to_string())?;
        if !self.running.load(Ordering::SeqCst) {
            return Err("未在录制中".into());
        }
        // 递增 generation 使录制循环退出
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        self.finishing.store(true, Ordering::SeqCst);
        // 如果正在暂停，恢复以让循环退出
        if self.paused.load(Ordering::SeqCst) {
            let mut pause_start = self.pause_start.lock().map_err(|e| e.to_string())?;
            if let Some(ps) = pause_start.take() {
                *self.paused_duration.lock().map_err(|e| e.to_string())? += ps.elapsed();
            }
            self.paused.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    /// 取消录制（直接丢弃，不编码）
    pub fn cancel(&self) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().map_err(|e| e.to_string())?;
        self.cancel_requested.store(true, Ordering::SeqCst);
        if self.running.load(Ordering::SeqCst) {
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.running.store(false, Ordering::SeqCst);
            self.finishing.store(true, Ordering::SeqCst);
            if self.paused.load(Ordering::SeqCst) {
                let mut pause_start = self.pause_start.lock().map_err(|e| e.to_string())?;
                if let Some(ps) = pause_start.take() {
                    *self.paused_duration.lock().map_err(|e| e.to_string())? += ps.elapsed();
                }
                self.paused.store(false, Ordering::SeqCst);
            }
        } else {
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.paused.store(false, Ordering::SeqCst);
        }
        self.finishing.store(false, Ordering::SeqCst);
        self.clear_result()?;
        Ok(())
    }

    pub fn cancel_requested(&self) -> bool {
        self.cancel_requested.load(Ordering::SeqCst)
    }

    fn clear_result(&self) -> Result<(), String> {
        let previous = self.result.lock().map_err(|e| e.to_string())?.take();
        if let Some(result) = previous {
            if let Some(path) = result.file_path {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }

    /// 是否正在录制
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// 是否暂停中
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    pub fn is_finishing(&self) -> bool {
        self.finishing.load(Ordering::SeqCst)
    }

    /// Ignore repeated global-hotkey events immediately after recording starts.
    pub fn can_stop_from_hotkey(&self) -> bool {
        self.start_time
            .lock()
            .ok()
            .and_then(|start| *start)
            .map(|start| start.elapsed() >= Duration::from_secs(3))
            .unwrap_or(false)
    }

    /// Stop a failed worker only when it still owns the active generation.
    pub fn fail_generation(&self, gen: u64) -> bool {
        if self
            .generation
            .compare_exchange(gen, gen.wrapping_add(1), Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.running.store(false, Ordering::SeqCst);
            self.paused.store(false, Ordering::SeqCst);
            self.finishing.store(false, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub fn finish_encoding(&self) {
        self.finishing.store(false, Ordering::SeqCst);
    }

    /// Claim encoder finalization for this worker. A user stop advances the
    /// generation before the worker observes it; automatic completion does not.
    fn claim_finalization(&self, gen: u64) -> bool {
        let _lifecycle = match self.lifecycle.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };
        if self.cancel_requested() {
            return false;
        }

        let current = self.generation.load(Ordering::SeqCst);
        if current == gen {
            if self
                .generation
                .compare_exchange(gen, gen.wrapping_add(1), Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return false;
            }
        } else if current != gen.wrapping_add(1) || self.running.load(Ordering::SeqCst) {
            return false;
        }

        self.running.store(false, Ordering::SeqCst);
        self.finishing.store(true, Ordering::SeqCst);
        true
    }

    /// 计算已录制时长（毫秒），扣除暂停时间
    pub fn elapsed_ms(&self) -> u64 {
        let Some(start) = self.start_time.lock().ok().and_then(|g| *g) else {
            return 0;
        };

        // 与 pause/resume/stop 保持同一加锁顺序（pause_start -> paused_duration），
        // 并持有 pause_start 锁直到读完 paused、当前暂停起点和累计暂停时长：
        // 否则 resume()/stop() 完成累计、清空 pause_start 的瞬间，这里可能既读到
        // 尚未清空的 pause_start，又段读到已累计的 paused_duration，把同一段暂停扣两次。
        let pause_start = self.pause_start.lock().ok();
        let mut elapsed = start.elapsed();

        // 如果当前处于暂停状态，减去本次暂停已经过的时间
        if self.paused.load(Ordering::SeqCst) {
            if let Some(ps) = pause_start.as_ref().and_then(|g| **g) {
                elapsed = elapsed.saturating_sub(ps.elapsed());
            }
        }

        let paused_dur = self
            .paused_duration
            .lock()
            .ok()
            .map(|g| *g)
            .unwrap_or(Duration::ZERO);
        drop(pause_start);
        elapsed.saturating_sub(paused_dur).as_millis() as u64
    }

    /// 获取已捕获帧数
    pub fn frame_count(&self) -> u64 {
        self.frame_count.load(Ordering::SeqCst)
    }

    /// 获取录制区域
    pub fn get_region(&self) -> Option<RecordRegion> {
        self.region.lock().ok().and_then(|g| g.clone())
    }

    /// 获取录制模式
    pub fn get_mode(&self) -> Option<RecordMode> {
        self.mode.lock().ok().and_then(|g| *g)
    }

    /// 获取帧率
    pub fn get_fps(&self) -> u32 {
        self.fps.load(Ordering::SeqCst)
    }

    /// 获取录制结果
    #[allow(dead_code)]
    pub fn take_result(&self) -> Option<RecordResult> {
        self.result.lock().ok().and_then(|mut g| g.take())
    }
}

// ─── BGRA → RGBA 转换 ────────────────────────────────────────────

fn bgra_to_rgba(bgra: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(bgra.len());
    for chunk in bgra.chunks_exact(4) {
        rgba.push(chunk[2]); // R
        rgba.push(chunk[1]); // G
        rgba.push(chunk[0]); // B
        rgba.push(chunk[3]); // A
    }
    rgba
}

fn new_gif_encoder<W: std::io::Write>(
    writer: W,
    encoder_speed: i32,
) -> image::codecs::gif::GifEncoder<W> {
    let mut encoder = image::codecs::gif::GifEncoder::new_with_speed(writer, encoder_speed);
    encoder
        .set_repeat(image::codecs::gif::Repeat::Infinite)
        .ok();
    encoder
}

/// 将一帧按实际采集间隔写入流式 GIF 编码器。
fn encode_gif_frame<W: std::io::Write>(
    encoder: &mut image::codecs::gif::GifEncoder<W>,
    img: image::RgbaImage,
    captured_ms: u64,
    previous_captured_ms: u64,
    fallback_delay_ms: u32,
) -> Result<(), image::ImageError> {
    let delay = image::Delay::from_numer_denom_ms(
        gif_frame_delay_ms(
            captured_ms.saturating_sub(previous_captured_ms),
            fallback_delay_ms,
        ),
        1,
    );
    encoder.encode_frame(image::Frame::from_parts(img, 0, 0, delay))
}

fn gif_frame_delay_ms(elapsed_ms: u64, fallback_ms: u32) -> u32 {
    let elapsed_ms = elapsed_ms.min(10_000) as u32;
    if elapsed_ms < 10 {
        fallback_ms
    } else {
        elapsed_ms
    }
}

/// 有效录制时长是否已达到上限（暂停时间不计入）。
fn recording_limit_reached(elapsed_ms: u64, max_duration_sec: u32) -> bool {
    elapsed_ms >= u64::from(max_duration_sec) * 1000
}

/// MP4 固定帧率管线的帧节奏补偿。
///
/// ffmpeg 从 stdin 按固定 `-r fps` 读取原始帧，无法给每帧单独指定时间戳。
/// 采集跟不上时，用上一帧重复填充缺口，使成片的画面时间轴与真实有效录制时间一致。
/// 编码本身跟不上时，写入会被管道阻塞；此时调用 `resync` 重置时间轴基准，
/// 避免把阻塞时间再换算成大量重复帧而进一步放大延迟。
#[derive(Debug)]
struct VideoFramePacer {
    fps: u32,
    max_frames: u64,
    frames_written: u64,
    base_elapsed_ms: u64,
    base_frames: u64,
}

impl VideoFramePacer {
    fn new(fps: u32, max_duration_sec: u32) -> Self {
        Self {
            fps,
            max_frames: u64::from(fps) * u64::from(max_duration_sec),
            frames_written: 0,
            base_elapsed_ms: 0,
            base_frames: 0,
        }
    }

    fn timeline_slot(&self, elapsed_ms: u64) -> u64 {
        let rel_ms = elapsed_ms.saturating_sub(self.base_elapsed_ms);
        let rel_frames = u64::from(self.fps).saturating_mul(rel_ms) / 1000;
        (self.base_frames + rel_frames).min(self.max_frames.saturating_sub(1))
    }

    /// 当前采集帧之前需要补写的上一帧重复次数。
    fn duplicates_needed(&self, elapsed_ms: u64) -> u64 {
        self.timeline_slot(elapsed_ms)
            .saturating_sub(self.frames_written)
    }

    fn record_written(&mut self) {
        self.frames_written += 1;
    }

    /// 以当前时刻和已写帧数为新基准（首帧或编码阻塞后使用）。
    fn resync(&mut self, elapsed_ms: u64) {
        self.base_elapsed_ms = elapsed_ms;
        self.base_frames = self.frames_written;
    }

    /// 停录时补齐末帧到有效停止时刻所需的帧数（不超过时长上限）。
    fn padding_needed(&self, elapsed_ms: u64) -> u64 {
        let rel_ms = elapsed_ms.saturating_sub(self.base_elapsed_ms);
        let rel_frames = (u64::from(self.fps).saturating_mul(rel_ms) + 999) / 1000;
        let target = (self.base_frames + rel_frames).min(self.max_frames);
        target.saturating_sub(self.frames_written)
    }
}

// ─── GIF 流式录制循环 ─────────────────────────────────────────────

fn gif_recording_loop(app: tauri::AppHandle, gen: u64) {
    let state = match app.try_state::<RecordingState>() {
        Some(s) => s,
        None => return,
    };

    let region = match state.get_region() {
        Some(r) => r,
        None => {
            let _ = app.emit(
                "recording-progress",
                serde_json::json!({ "type": "error", "message": "录制区域未设置" }),
            );
            return;
        }
    };

    let fps = state.get_fps().clamp(5, 30);
    let frame_interval = Duration::from_millis(1000 / fps as u64);
    let max_duration_sec = state.max_duration_sec.load(Ordering::SeqCst);

    // Large captures prioritize responsiveness over palette precision. NeuQuant's
    // highest sample factor is substantially faster for full-screen GIFs.
    let encoder_speed = if u64::from(region.width) * u64::from(region.height) >= 1280 * 720 {
        30
    } else {
        10
    };
    let mut gif_buf = LimitedVecWriter::new(MAX_GIF_OUTPUT_BYTES);
    let mut encoder = new_gif_encoder(&mut gif_buf, encoder_speed);

    // GIF 延迟：frame_delay_ms = 1000 / fps
    let frame_delay_ms = 1000u32 / fps;

    let mut frame_count: u32 = 0;
    let mut last_capture: Option<Instant> = None;
    // Hold one frame so its duration can use the actual interval to the next capture.
    // 时间戳使用扣除暂停后的有效录制时长，避免暂停时间被计入帧延时。
    let mut pending_frame: Option<(image::RgbaImage, u64)> = None;
    let mut encode_failed = false;

    crate::utils::logger::log(
        "recording",
        &format!(
            "GIF 录制开始: region=({},{}) {}x{}, fps={}, max_duration_sec={}",
            region.left, region.top, region.width, region.height, fps, max_duration_sec
        ),
    );

    while state.running.load(Ordering::SeqCst)
        && state.generation.load(Ordering::SeqCst) == gen
        && !recording_limit_reached(state.elapsed_ms(), max_duration_sec)
    {
        // 暂停时等待
        if state.paused.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
            last_capture = None; // 恢复后立即采集，不额外等待一个帧间隔
            continue;
        }

        // 帧率控制（首帧/恢复后立即采集，避免白等一个帧间隔）
        if let Some(previous_capture) = last_capture {
            let elapsed = previous_capture.elapsed();
            if elapsed < frame_interval {
                std::thread::sleep(frame_interval - elapsed);
            }
        }
        let captured_at = Instant::now();
        last_capture = Some(captured_at);
        let captured_active_ms = state.elapsed_ms();

        // 捕获屏幕区域
        // 前端已将选区框 border 改为 outline（向外延伸到遮罩区域），
        // 遮罩和控制面板在录制区域外，BitBlt 不会截到 overlay UI
        match crate::screenshot::capture_screen_region(
            region.left,
            region.top,
            region.width,
            region.height,
        ) {
            Ok(bgra) => {
                // BGRA → RGBA → Frame → encode → 释放
                let rgba = bgra_to_rgba(&bgra);
                if let Some(img) = image::RgbaImage::from_raw(region.width, region.height, rgba) {
                    // 构建 GIF 帧，使用 Delay::from_numer_denom_ms 设置帧延迟
                    if let Some((previous_img, previous_captured_ms)) = pending_frame.take() {
                        if encode_gif_frame(
                            &mut encoder,
                            previous_img,
                            captured_active_ms,
                            previous_captured_ms,
                            frame_delay_ms,
                        )
                        .is_err()
                        {
                            crate::utils::logger::log("recording", "GIF 编码帧失败");
                            encode_failed = true;
                            break;
                        }
                    }
                    pending_frame = Some((img, captured_active_ms));
                }

                frame_count += 1;
                let count = state.frame_count.fetch_add(1, Ordering::SeqCst) + 1;

                // 推送进度事件
                let _ = app.emit(
                    "recording-progress",
                    serde_json::json!({
                        "type": "frame",
                        "frameCount": count,
                        "elapsedMs": state.elapsed_ms(),
                    }),
                );
            }
            Err(e) => {
                crate::utils::logger::log("recording", &format!("capture failed: {}", e));
                // 单帧失败不终止，跳过继续
            }
        }
    }

    if encode_failed {
        let _ = state.fail_generation(gen);
        state.finish_encoding();
        let _ = app.emit(
            "recording-progress",
            serde_json::json!({ "type": "error", "message": "GIF 编码失败或输出超过 64 MiB 上限" }),
        );
        return;
    }

    if state.cancel_requested() {
        return;
    }

    if let Some((last_img, last_captured_ms)) = pending_frame.take() {
        if encode_gif_frame(
            &mut encoder,
            last_img,
            state.elapsed_ms(),
            last_captured_ms,
            frame_delay_ms,
        )
        .is_err()
        {
            crate::utils::logger::log("recording", "GIF final frame encoding failed");
            let _ = state.fail_generation(gen);
            state.finish_encoding();
            let _ = app.emit(
                "recording-progress",
                serde_json::json!({ "type": "error", "message": "GIF 编码失败或输出超过 64 MiB 上限" }),
            );
            return;
        }
    }

    // A cancellation may arrive while the final GIF frame is being encoded.
    if state.cancel_requested() || state.generation.load(Ordering::SeqCst) > gen.wrapping_add(1) {
        return;
    }

    crate::utils::logger::log(
        "recording",
        &format!("GIF 录制结束，共 {} 帧，开始编码", frame_count),
    );

    // 仅在 generation 未被 stop/cancel 修改时递增并清除 running
    // 防止覆盖新录制的 running=true
    if !state.claim_finalization(gen) {
        return;
    }

    if frame_count == 0 {
        let _ = app.emit(
            "recording-progress",
            serde_json::json!({
                "type": "error",
                "message": "未捕获到任何帧",
            }),
        );
        state.finish_encoding();
        return;
    }

    // 通知前端开始编码
    let _ = app.emit(
        "recording-progress",
        serde_json::json!({
            "type": "encoding",
            "frameCount": frame_count,
        }),
    );

    // drop encoder 刷新缓冲区
    drop(encoder);

    if state.cancel_requested() || state.generation.load(Ordering::SeqCst) != gen.wrapping_add(1) {
        state.finish_encoding();
        return;
    }
    let gif_bytes = gif_buf.into_inner();

    crate::utils::logger::log(
        "recording",
        &format!("GIF 编码完成: {} 字节", gif_bytes.len()),
    );

    let b64 = base64::engine::general_purpose::STANDARD.encode(&gif_bytes);
    let gif_bytes_len = gif_bytes.len();
    let _lifecycle = match state.lifecycle.lock() {
        Ok(guard) => guard,
        Err(_) => {
            state.finish_encoding();
            return;
        }
    };
    if state.cancel_requested() || state.generation.load(Ordering::SeqCst) != gen.wrapping_add(1) {
        state.finish_encoding();
        return;
    }
    // 结果只通过下面的 done 事件（gifBase64）交给前端。后端不再额外保存一份
    // raw + base64：64MB 的 GIF 会因此常驻约 149MB，而 RecordResult 目前没有任何
    // 读取方（take_result 无人调用）。保留结构本身，供将来真需要落盘结果时使用。
    if let Ok(mut guard) = state.result.lock() {
        *guard = Some(RecordResult {
            data: Vec::new(),
            base64: String::new(),
            file_path: None,
            frame_count,
            width: region.width,
            height: region.height,
            mode: RecordMode::Gif,
        });
    }

    let _ = app.emit(
        "recording-progress",
        serde_json::json!({
            "type": "done",
            "gifBase64": b64,
            "frameCount": frame_count,
            "width": region.width,
            "height": region.height,
            "sizeBytes": gif_bytes_len,
            "elapsedMs": state.elapsed_ms(),
        }),
    );
    state.finish_encoding();
}

// ─── 视频录制循环（ffmpeg pipe） ──────────────────────────────────

fn video_recording_loop(app: tauri::AppHandle, gen: u64) {
    let state = match app.try_state::<RecordingState>() {
        Some(s) => s,
        None => return,
    };

    let region = match state.get_region() {
        Some(r) => r,
        None => {
            let _ = app.emit(
                "recording-progress",
                serde_json::json!({ "type": "error", "message": "录制区域未设置" }),
            );
            return;
        }
    };

    let fps = state.get_fps().clamp(10, 60);

    // H.264 yuv420p 要求偶数宽高，奇数时 ffmpeg 会裁剪最右一列/最下一行。
    // 上报前端时使用裁剪后的实际视频尺寸，保证与成片一致。
    let video_width = region.width - (region.width % 2);
    let video_height = region.height - (region.height % 2);

    crate::utils::logger::log(
        "recording",
        &format!(
            "video thread entered gen={}, region=({},{}) {}x{}, fps={}",
            gen, region.left, region.top, region.width, region.height, fps
        ),
    );

    // 临时输出文件：写进本会话目录，清理时只会动已结束的会话
    let output_dir = session_dir().to_path_buf();
    let _ = std::fs::create_dir_all(&output_dir);
    let output_path = output_dir.join(format!("recording_{}.mp4", gen));

    crate::utils::logger::log(
        "recording",
        &format!("starting ffmpeg output={}", output_path.to_string_lossy()),
    );

    let mut ffmpeg_candidates = Vec::new();
    if let Ok(resource_dir) = app.path().resource_dir() {
        ffmpeg_candidates.push(resource_dir.join("ffmpeg.exe"));
        ffmpeg_candidates.push(resource_dir.join("binaries").join("ffmpeg.exe"));
        ffmpeg_candidates.push(resource_dir.join("ffmpeg-x86_64-pc-windows-msvc.exe"));
    }

    let mut ffmpeg = match video_encoder::FfmpegEncoder::new(
        region.width,
        region.height,
        fps,
        &output_path,
        &ffmpeg_candidates,
    ) {
        Ok(e) => e,
        Err(e) => {
            if !state.fail_generation(gen) {
                return;
            }
            let _ = app.emit(
                "recording-progress",
                serde_json::json!({
                    "type": "error",
                    "message": format!("启动 ffmpeg 失败: {}", e),
                }),
            );
            return;
        }
    };

    crate::utils::logger::log("recording", "ffmpeg started");

    let frame_interval = Duration::from_millis(1000 / fps as u64);
    let max_duration_sec = state.max_duration_sec.load(Ordering::SeqCst);
    let mut pacer = VideoFramePacer::new(fps, max_duration_sec);
    // 录制时长/时间轴从 ffmpeg 就绪后开始计：ffmpeg 启动耗时不能吃掉用户的录制时长，
    // 否则启动慢时会少录甚至一帧都录不到。
    let recording_start_ms = state.elapsed_ms();
    let active_elapsed_ms = || state.elapsed_ms().saturating_sub(recording_start_ms);
    let mut frame_count: u32 = 0;
    let mut write_error: Option<String> = None;
    let mut last_capture: Option<Instant> = None;
    let mut last_frame: Option<Vec<u8>> = None;
    let mut encoder_lagging = false;

    crate::utils::logger::log(
        "recording",
        &format!(
            "视频录制开始: region=({},{}) {}x{}, fps={}, max_duration_sec={}",
            region.left, region.top, region.width, region.height, fps, max_duration_sec
        ),
    );

    while state.running.load(Ordering::SeqCst)
        && state.generation.load(Ordering::SeqCst) == gen
        && !recording_limit_reached(active_elapsed_ms(), max_duration_sec)
    {
        if state.paused.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
            last_capture = None;
            continue;
        }

        // 首帧/恢复后立即采集，避免把启动或恢复时间算进帧节奏
        if let Some(previous_capture) = last_capture {
            let elapsed = previous_capture.elapsed();
            if elapsed < frame_interval {
                std::thread::sleep(frame_interval - elapsed);
            }
        }
        last_capture = Some(Instant::now());

        // 捕获屏幕区域
        // 前端已将选区框 border 改为 outline（向外延伸到遮罩区域），
        // 遮罩和控制面板在录制区域外，BitBlt 不会截到 overlay UI
        match crate::screenshot::capture_screen_region(
            region.left,
            region.top,
            region.width,
            region.height,
        ) {
            Ok(bgra) => {
                let active_ms = active_elapsed_ms();
                let duplicates = if encoder_lagging || last_frame.is_none() {
                    pacer.resync(active_ms);
                    0
                } else {
                    pacer.duplicates_needed(active_ms)
                };

                let mut slow_write = false;
                if let Some(previous) = last_frame.as_deref() {
                    for _ in 0..duplicates {
                        let started = Instant::now();
                        let result = ffmpeg.write_frame(previous);
                        let write_time = started.elapsed();
                        if let Err(e) = result {
                            crate::utils::logger::log(
                                "recording",
                                &format!("ffmpeg write frame failed: {}", e),
                            );
                            write_error = Some(e);
                            break;
                        }
                        pacer.record_written();
                        if write_time >= frame_interval {
                            slow_write = true;
                            break;
                        }
                    }
                }

                if write_error.is_none() {
                    let started = Instant::now();
                    let result = ffmpeg.write_frame(&bgra);
                    let write_time = started.elapsed();
                    if let Err(e) = result {
                        crate::utils::logger::log(
                            "recording",
                            &format!("ffmpeg write frame failed: {}", e),
                        );
                        write_error = Some(e);
                    } else {
                        pacer.record_written();
                        if write_time >= frame_interval {
                            slow_write = true;
                        }
                        encoder_lagging = slow_write;
                        last_frame = Some(bgra);
                        frame_count += 1;
                        let count = state.frame_count.fetch_add(1, Ordering::SeqCst) + 1;
                        let _ = app.emit(
                            "recording-progress",
                            serde_json::json!({
                                "type": "frame",
                                "frameCount": count,
                                "elapsedMs": active_elapsed_ms(),
                            }),
                        );
                    }
                }

                if write_error.is_some() {
                    break;
                }
            }
            Err(e) => {
                crate::utils::logger::log("recording", &format!("capture failed: {}", e));
            }
        }
    }

    // 末帧补齐到实际停止的有效时刻，避免最后一帧提前结束成片。
    if write_error.is_none() && !state.cancel_requested() && frame_count > 0 {
        let padding = pacer.padding_needed(active_elapsed_ms());
        // 用户手动停止时 generation 已变为 gen + 1，此时仍应补齐到停止时刻；
        // 仅当补齐过程中再次发生停止/取消（generation 再次变化）时中断。
        let pad_generation = state.generation.load(Ordering::SeqCst);
        if let Some(previous) = last_frame.as_deref() {
            for _ in 0..padding {
                if state.cancel_requested()
                    || state.generation.load(Ordering::SeqCst) != pad_generation
                {
                    break;
                }
                if let Err(e) = ffmpeg.write_frame(previous) {
                    crate::utils::logger::log(
                        "recording",
                        &format!("ffmpeg write frame failed: {}", e),
                    );
                    write_error = Some(e);
                    break;
                }
                pacer.record_written();
            }
        }
    }

    if let Some(error) = write_error {
        let _ = ffmpeg.finish(Duration::from_secs(5));
        let _ = std::fs::remove_file(&output_path);
        if !state.fail_generation(gen) {
            // A concurrent stop/cancel already changed the generation. The
            // worker still owns no result, so release the finishing gate.
            state.finish_encoding();
            return;
        }
        let _ = app.emit(
            "recording-progress",
            serde_json::json!({ "type": "error", "message": format!("ffmpeg 写入失败: {}", error) }),
        );
        return;
    }

    // 仅在 generation 未被 stop/cancel 修改时递增并清除 running
    if !state.claim_finalization(gen) {
        let _ = ffmpeg.finish(Duration::from_secs(5));
        let _ = std::fs::remove_file(&output_path);
        return;
    }

    if frame_count == 0 {
        let _ = ffmpeg.finish(Duration::from_secs(5));
        let _ = std::fs::remove_file(&output_path);
        let _ = app.emit(
            "recording-progress",
            serde_json::json!({ "type": "error", "message": "未捕获到任何帧" }),
        );
        state.finish_encoding();
        return;
    }

    if state.cancel_requested() || state.generation.load(Ordering::SeqCst) != gen.wrapping_add(1) {
        let _ = ffmpeg.finish(Duration::from_secs(5));
        let _ = std::fs::remove_file(&output_path);
        return;
    }

    let _ = app.emit(
        "recording-progress",
        serde_json::json!({ "type": "encoding", "frameCount": frame_count }),
    );

    // 关闭 ffmpeg 并等待编码完成
    if let Err(e) = ffmpeg.finish_with_cancel(Duration::from_secs(30), || {
        state.cancel_requested() || state.generation.load(Ordering::SeqCst) != gen.wrapping_add(1)
    }) {
        let _ = std::fs::remove_file(&output_path);
        if state.cancel_requested()
            || state.generation.load(Ordering::SeqCst) != gen.wrapping_add(1)
        {
            return;
        }
        let _ = app.emit(
            "recording-progress",
            serde_json::json!({ "type": "error", "message": format!("ffmpeg 编码失败: {}", e) }),
        );
        state.finish_encoding();
        return;
    }

    let _lifecycle = match state.lifecycle.lock() {
        Ok(guard) => guard,
        Err(_) => {
            let _ = std::fs::remove_file(&output_path);
            state.finish_encoding();
            return;
        }
    };
    if state.cancel_requested() || state.generation.load(Ordering::SeqCst) != gen.wrapping_add(1) {
        let _ = std::fs::remove_file(&output_path);
        state.finish_encoding();
        return;
    }

    let video_bytes_len = std::fs::metadata(&output_path)
        .map(|m| m.len() as usize)
        .unwrap_or(0);
    let video_path = output_path.to_string_lossy().to_string();

    crate::utils::logger::log(
        "recording",
        &format!("视频编码完成: {} 字节", video_bytes_len),
    );

    if let Ok(mut guard) = state.result.lock() {
        *guard = Some(RecordResult {
            data: Vec::new(),
            base64: String::new(),
            file_path: Some(video_path.clone()),
            frame_count,
            width: video_width,
            height: video_height,
            mode: RecordMode::Video,
        });
    }

    let _ = app.emit(
        "recording-progress",
        serde_json::json!({
            "type": "done",
            "videoPath": video_path,
            "frameCount": frame_count,
            "width": video_width,
            "height": video_height,
            "sizeBytes": video_bytes_len,
            "elapsedMs": active_elapsed_ms(),
        }),
    );
    state.finish_encoding();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_rgba_swaps_red_and_blue_channels() {
        assert_eq!(bgra_to_rgba(&[1, 2, 3, 4]), vec![3, 2, 1, 4]);
    }

    fn rgba_frame(bgra: &[u8], width: u32, height: u32) -> image::RgbaImage {
        image::RgbaImage::from_raw(width, height, bgra_to_rgba(bgra)).unwrap()
    }

    #[test]
    fn gif_encoder_writes_multiframe_gif_with_expected_colors_and_delays() {
        use image::AnimationDecoder as _;

        // 2x2 红、蓝 BGRA 帧
        let red = vec![
            0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
        ];
        let blue = vec![
            255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
        ];

        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut encoder = new_gif_encoder(&mut buf, 10);
            // 帧延时来自实际采集间隔：50ms、100ms
            encode_gif_frame(&mut encoder, rgba_frame(&red, 2, 2), 50, 0, 100).unwrap();
            encode_gif_frame(&mut encoder, rgba_frame(&blue, 2, 2), 150, 50, 100).unwrap();
        }
        let bytes = buf.into_inner();

        assert!(bytes.starts_with(b"GIF"));
        assert!(
            bytes.windows(11).any(|w| w == b"NETSCAPE2.0"),
            "应写入无限循环扩展"
        );

        let decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&bytes)).unwrap();
        let frames: Vec<_> = decoder.into_frames().collect::<Result<_, _>>().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].buffer().get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(frames[1].buffer().get_pixel(0, 0).0, [0, 0, 255, 255]);
        assert_eq!(frames[0].delay().numer_denom_ms(), (50, 1));
        assert_eq!(frames[1].delay().numer_denom_ms(), (100, 1));
    }

    #[test]
    fn gif_frame_delay_uses_the_actual_capture_interval() {
        assert_eq!(gif_frame_delay_ms(1_500, 100), 1_500);
        assert_eq!(gif_frame_delay_ms(0, 100), 100);
    }

    #[test]
    fn elapsed_ms_excludes_pause_time_for_gif_frame_delays() {
        let state = RecordingState::default();
        state.running.store(true, Ordering::SeqCst);
        *state.start_time.lock().unwrap() = Some(Instant::now());

        std::thread::sleep(Duration::from_millis(20));
        state.pause().unwrap();
        let before_pause = state.elapsed_ms();
        std::thread::sleep(Duration::from_millis(200));
        state.resume().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let after_resume = state.elapsed_ms();
        // 暂停期间 200ms 不应计入有效录制时间
        assert!(
            after_resume.saturating_sub(before_pause) < 150,
            "resume 后有效时长多算了暂停时间: before={before_pause}, after={after_resume}"
        );

        state.pause().unwrap();
        let before_stop = state.elapsed_ms();
        std::thread::sleep(Duration::from_millis(200));
        state.stop().unwrap();
        let after_stop = state.elapsed_ms();
        // 暂停中直接结束，末帧延时不应包含暂停等待
        assert!(
            after_stop.saturating_sub(before_stop) < 100,
            "暂停中结束多算了暂停时间: before={before_stop}, after={after_stop}"
        );
    }

    #[test]
    fn recording_limit_is_based_on_effective_elapsed_time() {
        assert!(!recording_limit_reached(9_999, 10));
        assert!(recording_limit_reached(10_000, 10));
        assert!(recording_limit_reached(12_000, 10));
        assert!(recording_limit_reached(1_000, 1));
    }

    #[test]
    fn video_pacer_pads_slow_capture_intervals() {
        let mut pacer = VideoFramePacer::new(10, 60);
        // 首帧在 50ms 处采集：以它为时间轴起点。
        pacer.resync(50);
        pacer.record_written();
        assert_eq!(pacer.frames_written, 1);

        // 下一帧在 450ms 才采集到，中间 400ms 需补 3 帧重复上一帧。
        assert_eq!(pacer.duplicates_needed(450), 3);
        for _ in 0..3 {
            pacer.record_written();
        }
        pacer.record_written(); // 当前帧
        assert_eq!(pacer.frames_written, 5);

        // 正常情况下按帧间隔采集不需要补帧。
        assert_eq!(pacer.duplicates_needed(550), 0);
        pacer.record_written();
        assert_eq!(pacer.frames_written, 6);
    }

    #[test]
    fn video_pacer_padding_stops_at_duration_limit() {
        let mut pacer = VideoFramePacer::new(10, 1);
        pacer.resync(0);
        pacer.record_written(); // 第 0 帧
        // 停录在 950ms，需补到 10 帧（上限 1 秒 × 10fps）。
        assert_eq!(pacer.padding_needed(950), 9);
        // 超过时长上限也不会超出上限帧数。
        assert_eq!(pacer.padding_needed(5_000), 9);
    }

    #[test]
    fn video_pacer_resync_discards_encoder_backlog() {
        let mut pacer = VideoFramePacer::new(10, 10);
        pacer.resync(0);
        pacer.record_written();
        // 编码阻塞导致下一帧直到 500ms 才写入：重置基准，不补 4 帧重复。
        pacer.resync(500);
        assert_eq!(pacer.duplicates_needed(500), 0);
        pacer.record_written();
        // 之后间隔 200ms（跳过一帧）只补 1 帧。
        assert_eq!(pacer.duplicates_needed(700), 1);
        assert_eq!(pacer.padding_needed(700), 1);
    }

    fn scratch(prefix: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!("{prefix}-{}-{stamp}", std::process::id()))
    }

    /// 创建 junction；环境不支持（ReFS/网络盘/权限）时返回 `false`，由调用方跳过。
    #[cfg(windows)]
    fn create_junction(link: &std::path::Path, target: &std::path::Path) -> bool {
        use std::os::windows::process::CommandExt;

        let mut cmd = std::process::Command::new("cmd");
        cmd.arg("/c").raw_arg(format!(
            "mklink /J \"{}\" \"{}\"",
            link.display(),
            target.display()
        ));
        cmd.status().map(|status| status.success()).unwrap_or(false)
    }

    /// 建立并持有会话锁；返回的 `File` 需保持存活（drop 即释放）。
    #[cfg(windows)]
    fn hold_session_lock(dir: &std::path::Path) -> std::fs::File {
        std::fs::create_dir_all(dir).unwrap();
        open_session_lock(&dir.join(SESSION_LOCK_FILE)).expect("应能建立会话锁")
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_sessions_removes_dead_and_legacy_but_keeps_live_and_own() {
        let root = scratch("levitaire-recording-sessions");
        let base = root.join("base");
        let own = base.join("session-own");
        let live = base.join("session-live");
        let dead = base.join("session-dead");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join(SESSION_LOCK_FILE), b"").unwrap();
        std::fs::write(dead.join("recording_1.mp4"), b"x").unwrap();
        let live_lock = hold_session_lock(&live);
        std::fs::write(live.join("recording_7.mp4"), b"y").unwrap();
        // 旧版本直接放在根目录的散落文件，以及会话目录消失后遗留的锁文件
        std::fs::write(base.join("recording_3.mp4"), b"z").unwrap();
        std::fs::write(base.join(SESSION_LOCK_FILE), b"").unwrap();

        assert!(cleanup_sessions_under(&base, &own));
        assert!(own.exists(), "自己的会话目录不能删");
        assert!(live.join("recording_7.mp4").exists(), "存活会话不能删");
        assert!(!dead.exists(), "已结束会话应删除");
        assert!(!base.join("recording_3.mp4").exists(), "旧版散落文件应删除");
        assert!(!base.join(SESSION_LOCK_FILE).exists(), "孤立锁文件应删除");

        drop(live_lock);
        assert!(cleanup_sessions_under(&base, &own));
        assert!(!live.exists(), "锁释放后会话目录应删除");
        // 目录不存在视为「没有可清理的东西」
        assert!(cleanup_sessions_under(&root.join("missing"), &own));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn session_lock_reports_owner_until_released() {
        let root = scratch("levitaire-recording-lock");
        std::fs::create_dir_all(&root).unwrap();
        let lock_path = root.join(SESSION_LOCK_FILE);
        let held = open_session_lock(&lock_path).unwrap();
        assert!(session_lock_is_held(&lock_path), "被占用时应视为存活");
        drop(held);
        assert!(!session_lock_is_held(&lock_path), "释放后应视为已结束");
        assert!(
            !session_lock_is_held(&root.join("missing.lock")),
            "锁文件不存在时应视为已结束"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 临时目录里的联接点只能删链接本身，不能跟着删它指向的内容。
    #[cfg(windows)]
    #[test]
    fn cleanup_sessions_does_not_follow_reparse_points() {
        let root = scratch("levitaire-recording-junction");
        let base = root.join("base");
        let target = root.join("target");
        let own = base.join("session-own");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"keep").unwrap();
        let link = base.join("link");
        if !create_junction(&link, &target) {
            eprintln!("跳过：当前环境无法创建 junction");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        assert!(cleanup_sessions_under(&base, &own));
        assert!(!link.exists(), "链接本身应被删除");
        assert_eq!(
            std::fs::read(target.join("keep.txt")).unwrap(),
            b"keep",
            "链接指向的内容不能删"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 根目录本身是链接时直接放弃清理（否则 `read_dir` 会跟进去删目标内容）。
    #[cfg(windows)]
    #[test]
    fn cleanup_sessions_refuses_linked_root() {
        let root = scratch("levitaire-recording-junction-root");
        let target = root.join("target");
        let link = root.join("link");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), b"keep").unwrap();
        if !create_junction(&link, &target) {
            eprintln!("跳过：当前环境无法创建 junction");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        assert!(
            !cleanup_sessions_under(&link, &link.join("session-own")),
            "根目录是链接时必须放弃清理"
        );
        assert_eq!(
            std::fs::read(target.join("keep.txt")).unwrap(),
            b"keep",
            "链接指向的内容不能删"
        );

        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_generation_releases_the_recording_state() {
        let state = RecordingState::default();
        state.running.store(true, Ordering::SeqCst);
        state.finishing.store(true, Ordering::SeqCst);

        assert!(state.fail_generation(0));
        assert!(!state.is_running());
        assert!(!state.is_finishing());
        assert!(!state.fail_generation(0));
    }

    #[test]
    fn finalization_claim_accepts_automatic_and_user_stop_generations() {
        let automatic = RecordingState::default();
        automatic.running.store(true, Ordering::SeqCst);
        automatic.generation.store(7, Ordering::SeqCst);
        assert!(automatic.claim_finalization(7));
        assert_eq!(automatic.generation.load(Ordering::SeqCst), 8);
        assert!(automatic.is_finishing());

        let stopped = RecordingState::default();
        stopped.running.store(true, Ordering::SeqCst);
        stopped.generation.store(7, Ordering::SeqCst);
        stopped.stop().unwrap();
        assert!(stopped.claim_finalization(7));
        assert_eq!(stopped.generation.load(Ordering::SeqCst), 8);
        assert!(stopped.is_finishing());
    }

    #[test]
    fn limited_writer_rejects_output_above_its_cap() {
        use std::io::Write;

        let mut writer = LimitedVecWriter::new(3);
        writer.write_all(&[1, 2, 3]).unwrap();
        assert!(writer.write_all(&[4]).is_err());
        assert_eq!(writer.into_inner(), vec![1, 2, 3]);
    }
}
