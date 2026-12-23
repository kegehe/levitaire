//! 快速输入转盘工具 —— 状态管理与命令实现。
//!
//! 交互流程（武器轮盘式，点击切换）：
//! 1. 用户点击触发键（默认 CapsLock）→ keyboard hook 检测 keydown
//! 2. 进入 quick_input_mode：mouse hook 开始 emit "quick-input-mouse-move" {x,y}
//!    前端显示以触键为中心的转盘，根据鼠标角度高亮扇区
//! 3. 用户再次点击触发键 → keydown → toggle_wheel 关闭并取消；或
//!    在目标扇区单击鼠标 → mouse hook 捕获点击 → emit "quick-input-click"，前端按当前高亮输入
//! 4. 前端关闭转盘，若选中了某项则调用 quick_input_paste 输入文本
//!
//! 转盘窗口 focusable=false，绝不抢焦点（目标输入框需保持焦点接收 Ctrl+V）。
//! 鼠标移动/点击事件由后端 hook emit，不依赖前端 DOM（无焦点窗口收不到 DOM 事件）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicPtr, AtomicU16, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
use std::sync::Mutex;
#[cfg(not(test))]
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

// ─── 转盘模式状态 ──────────────────────────────────────────────

/// 是否处于转盘模式（mouse hook 据此决定是否 emit 鼠标移动）
static QUICK_INPUT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Serialize wheel lifecycle transitions across keyboard-hook, mouse-hook,
/// timeout, and frontend command threads. Without this, a second toggle can
/// observe `active=true` while the first `begin_wheel` is still showing the
/// window and then be overwritten by the stale start sequence.
static WHEEL_LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());

/// overlay 窗口的 HWND（ensure_window 创建后缓存）。
/// 钩子线程用 IsWindowVisible 直接查询可见性，避免调用 get_webview_window
/// 争用 Tauri 内部窗口锁（设置窗口创建期间可能阻塞钩子回调导致被系统卸载）。
static OVERLAY_HWND: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

/// 转盘激活状态的起始时间戳（毫秒），用于区分「正在显示中」与「激活卡死」
static QUICK_INPUT_ACTIVE_AT: AtomicU64 = AtomicU64::new(0);
static QUICK_INPUT_X: AtomicI32 = AtomicI32::new(0);
static QUICK_INPUT_Y: AtomicI32 = AtomicI32::new(0);
static QUICK_INPUT_GENERATION: AtomicU64 = AtomicU64::new(0);

/// 转盘窗口的逻辑边长（CSS px），与前端 `QuickInputTool.tsx` 的 `WINDOW_SIZE` 必须一致：
/// 前端按它排布 SVG（盘面半径、扇区、中心环都是相对这个边长的），后端按它乘显示器缩放比
/// 算窗口的物理尺寸。两边对不上，转盘就会溢出窗口被裁掉。
const WINDOW_SIZE_LOGICAL: f64 = 320.0;

/// 自愈阈值：active 置位后转盘持续不可见超过该时长才判定为卡死并自愈复位。
/// 避免误伤「刚触发、窗口正在 show」窗口期内的快速二次触发（该窗口期应正常走关闭分支）。
const WHEEL_HEAL_AFTER_MS: u64 = 400;

/// 触发键的虚拟键码（默认 VK_CAPITAL = 0x14）。
/// 0 表示未配置/工具禁用，keyboard hook 不响应。
static TRIGGER_VK: AtomicU16 = AtomicU16::new(0);

/// 触发键是否当前处于按下状态（防止 OS 自动重复 keydown 导致反复唤起）
static TRIGGER_DOWN: AtomicBool = AtomicBool::new(false);

/// 触发模式：1 = 单击切换（点击唤出/再点击关闭，鼠标点击扇区选中），
/// 2 = 按住唤起（按住显示转盘，松开时按当前高亮扇区选中输入）。
/// 默认单击切换模式。
static TRIGGER_MODE: AtomicU8 = AtomicU8::new(1);

/// 前端当前高亮的扇区索引（-1 = 无选中）。由前端在转盘内移动鼠标时同步，
/// 供「按住唤起」模式在松开触发键时读取并作为选中项。
static CURRENT_HIGHLIGHT: AtomicI32 = AtomicI32::new(-1);

/// 当前层级里「父级扇区」的索引集合（片段带子项时，点击/松开落在这些扇区上
/// 表示进入子转盘而不是输入文本）。由前端在每次换级渲染后通过命令同步。
/// 会话开始时清空；后端不解析片段内容，只认这份索引表。
static WHEEL_PARENTS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// 同步当前层级的父级扇区索引（转盘前端在每次换级后调用）。
pub fn set_wheel_parents(indices: Vec<usize>) {
    if let Ok(mut parents) = WHEEL_PARENTS.lock() {
        *parents = indices;
    }
}

/// 读取当前层级的父级扇区索引快照。
/// 锁中毒时按「无父级」降级：点击父级扇区会退化为普通选择，不会卡死。
fn wheel_parents() -> Vec<usize> {
    WHEEL_PARENTS
        .lock()
        .map(|parents| parents.clone())
        .unwrap_or_default()
}

/// 按住模式收到 keyup 后，等待前端按 keyup 时的鼠标坐标结算选中项。
/// 这段很短的确认阶段避免异步 IPC 中的最新高亮尚未抵达时就结束会话。
static HOLD_CONFIRM_PENDING: AtomicBool = AtomicBool::new(false);
static HOLD_CONFIRM_X: AtomicI32 = AtomicI32::new(0);
static HOLD_CONFIRM_Y: AtomicI32 = AtomicI32::new(0);
/// keyup 早于 begin_wheel 完成时暂存释放状态，由唤起线程补发确认请求。
static HOLD_RELEASE_PENDING: AtomicBool = AtomicBool::new(false);
/// keyup 瞬间的鼠标物理坐标。与 HOLD_RELEASE_PENDING 配合使用：先写坐标，
/// 再置 pending，读取方用 SeqCst 保证看到同一份快照。
static HOLD_RELEASE_X: AtomicI32 = AtomicI32::new(0);
static HOLD_RELEASE_Y: AtomicI32 = AtomicI32::new(0);

const HOLD_CONFIRM_TIMEOUT_MS: u64 = 500;

/// 触发模式常量
pub const MODE_CLICK: u8 = 1;
pub const MODE_HOLD: u8 = 2;

// ─── 音效反馈 ──────────────────────────────────────────────────

/// 音效开关（由命令层在配置变更时同步）。
/// 默认 false：转盘会被高频唤起，新增的声音不该在用户没同意前就出现。
static SOUND_ENABLED: AtomicBool = AtomicBool::new(false);

/// 音效风格：是否播放「切扇区」刻度音。
///
/// 只用一个 bool 而不是完整风格串，是因为三种风格实际只区分两件事
/// （有没有刻度音 / 要不要静音），静音由 SOUND_ENABLED 表达，这里只剩刻度音。
/// `none` 风格落库时会被归一化成「关闭音效」，因此不会流到这里。
static SOUND_TICK_ENABLED: AtomicBool = AtomicBool::new(true);

/// 音效音量百分比（0-100）。0 视为静音。
static SOUND_VOLUME: AtomicUsize = AtomicUsize::new(45);

/// 同一次转盘会话内已经播放过刻度音的最大扇区索引，避免同一扇区反复响。
/// 用 `-2` 作为哨兵：`-1` 是「无选中」，不能与「还没响过任何扇区」混淆。
static SOUND_LAST_TICK_SECTOR: AtomicI32 = AtomicI32::new(-2);

/// 同步音效配置到运行时（开关 / 风格 / 音量）。
/// 命令层在初始化与配置变更时调用；`style` 传原始串，在这里归一化。
pub fn set_sound_config(enabled: bool, style: &str, volume: u32) {
    // `none` 风格等价于「静音」，直接并入开关，避免调用方还要自己判断两处。
    let style_none = crate::config::normalize_sound_style(style) == crate::config::SOUND_STYLE_NONE;
    SOUND_ENABLED.store(enabled && !style_none, Ordering::SeqCst);
    SOUND_TICK_ENABLED.store(
        crate::config::normalize_sound_style(style) != crate::config::SOUND_STYLE_MINIMAL,
        Ordering::SeqCst,
    );
    SOUND_VOLUME.store(
        volume.min(crate::config::SOUND_VOLUME_MAX) as usize,
        Ordering::SeqCst,
    );
}

/// 播放一个转盘音效，按当前配置过滤。`is_tick` 的音效受风格开关约束。
/// 关闭、音量 0、或极简风格下的刻度音都直接返回，不产生播放线程。
///
/// ⚠️ 调用点包含 keyboard / mouse hook 线程（`end_wheel_inner` 会从 keyup 分支进来），
/// 因此这里必须**只做原子读 + 起线程**：`play_cue` 内部是 `std::thread::spawn`，
/// 建线程耗时在微秒级，远低于 LowLevelHooksTimeout。绝不能在这里改成同步播放
/// （合成 WAV + WinRT 初始化会到毫秒级，超时会让系统静默卸载整个钩子）。
/// 配置读取全部走原子量而不是 `ConfigManager`，也是为了不在钩子线程上抢配置锁。
pub fn play_sound(cue: crate::sound::Cue, is_tick: bool) {
    if !SOUND_ENABLED.load(Ordering::SeqCst) {
        return;
    }
    if is_tick && !SOUND_TICK_ENABLED.load(Ordering::SeqCst) {
        return;
    }
    let volume = SOUND_VOLUME.load(Ordering::SeqCst);
    if volume == 0 {
        return;
    }
    crate::sound::play_cue(cue, volume as f64 / 100.0);
}

/// 扇区高亮变化时播放刻度音：同一扇区不重复响。
/// 非刻度类音效（唤出/确认/取消）不走这里。
fn play_tick_if_sector_changed(index: i32) {
    let previous = SOUND_LAST_TICK_SECTOR.swap(index, Ordering::SeqCst);
    if !should_tick_for_sector(previous, index) {
        return;
    }
    play_sound(crate::sound::Cue::Tick, true);
}

/// 该不该为这次高亮变化响一声刻度音。
///
/// 两条判据缺一不可：
/// - **同一扇区不重复响**。前端已有 `highlightedRef` 去重，这里是第二层；
///   少了它，任何绕过前端去重的调用路径（或前端的轻微抖动）都会连响。
/// - **`-1`（中心死区）不响**。死区不是「某个扇区」，鼠标划到圆心是为了看中心
///   放大的完整标签 —— 那是一段没有换扇区的动作，响一声等于误报"你换了个扇区"。
///   只按 `previous != index` 判断会把「扇区 → 死区」和「死区 → 扇区」都当成换扇区，
///   用户来回穿过圆心就会听到一串多余的"咔咔"。
fn should_tick_for_sector(previous: i32, current: i32) -> bool {
    current >= 0 && previous != current
}
/// 转盘模式是否激活
pub fn is_active() -> bool {
    QUICK_INPUT_ACTIVE.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickInputState {
    pub active: bool,
    pub x: i32,
    pub y: i32,
    pub generation: u64,
    pub hold_confirm_pending: bool,
    pub hold_confirm_x: i32,
    pub hold_confirm_y: i32,
}

pub fn state() -> QuickInputState {
    QuickInputState {
        active: is_active(),
        x: QUICK_INPUT_X.load(Ordering::SeqCst),
        y: QUICK_INPUT_Y.load(Ordering::SeqCst),
        generation: QUICK_INPUT_GENERATION.load(Ordering::SeqCst),
        hold_confirm_pending: HOLD_CONFIRM_PENDING.load(Ordering::SeqCst),
        hold_confirm_x: HOLD_CONFIRM_X.load(Ordering::SeqCst),
        hold_confirm_y: HOLD_CONFIRM_Y.load(Ordering::SeqCst),
    }
}

/// 当前是否处于「按住唤起」模式
pub fn is_hold_mode() -> bool {
    TRIGGER_MODE.load(Ordering::SeqCst) == MODE_HOLD
}

/// 设置触发模式（1=单击切换，2=按住唤起）。由命令层在配置变更时调用。
pub fn set_mode(mode: u8) {
    TRIGGER_MODE.store(mode, Ordering::SeqCst);
}

/// 更新前端同步过来的高亮扇区索引（-1 = 无选中）
///
/// 刻度音在这里播而不是在前端：前端只是「报告高亮的扇区」，而是否真的
/// 值得响一声（同一扇区重复上报不响、极简风格不响、音效关掉不响）是后端
/// 已经持有全部状态的判断，放这里能一次收口，前端不需要知道音效存在。
pub fn set_highlight(idx: i32) {
    CURRENT_HIGHLIGHT.store(idx, Ordering::SeqCst);
    play_tick_if_sector_changed(idx);
}

/// 当前配置的触发键 vk_code（0 = 未启用）
pub fn trigger_vk() -> u16 {
    TRIGGER_VK.load(Ordering::SeqCst)
}

/// 设置触发键 vk_code（0 = 禁用）。由命令层在配置变更时调用。
pub fn set_trigger_vk(vk: u16) {
    TRIGGER_VK.store(vk, Ordering::SeqCst);
}

/// 触发键是否已按下（去重用）
pub fn is_trigger_down() -> bool {
    TRIGGER_DOWN.load(Ordering::SeqCst)
}

/// 标记触发键按下状态
pub fn set_trigger_down(down: bool) {
    TRIGGER_DOWN.store(down, Ordering::SeqCst);
}

/// 清除上一次按住会话可能留下的释放标记，在新的 keydown 开始时调用。
pub fn reset_hold_release_pending() {
    HOLD_RELEASE_PENDING.store(false, Ordering::SeqCst);
}

/// 记录按住模式 keyup 发生瞬间的坐标，供尚未完成唤起的后台线程补偿处理。
pub fn mark_hold_release_pending(x: i32, y: i32) {
    HOLD_RELEASE_X.store(x, Ordering::SeqCst);
    HOLD_RELEASE_Y.store(y, Ordering::SeqCst);
    HOLD_RELEASE_PENDING.store(true, Ordering::SeqCst);
}

/// 查询是否有待处理的释放快照。快照由 request_hold_confirmation 消费，
/// 不能在 begin_wheel 补偿检查阶段提前清除。
pub fn is_hold_release_pending() -> bool {
    HOLD_RELEASE_PENDING.load(Ordering::SeqCst)
}

/// 预创建转盘 overlay 窗口（隐藏、透明、不可聚焦）。首次调用创建，窗口已存在时为空操作。
/// 应用启动时和工具启用时各调用一次，确保键盘钩子触发后 emit_to 能找到目标窗口。
/// 创建/复用后缓存窗口 HWND，供 wheel_visible() 在钩子线程轻量查询可见性。
pub fn ensure_window(app: &tauri::AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("quick-input-overlay") {
        // 窗口已存在：刷新缓存 HWND，防止句柄过期
        if let Ok(hwnd) = win.hwnd() {
            OVERLAY_HWND.store(hwnd.0, Ordering::SeqCst);
        }
        return Ok(());
    }
    use tauri::{WebviewUrl, WebviewWindowBuilder};
    let win = WebviewWindowBuilder::new(
        app,
        "quick-input-overlay",
        WebviewUrl::App("index.html".into()),
    )
    .title("Levitaire Quick Input")
    // 逻辑尺寸，建窗时按所在显示器的缩放比换算物理尺寸。这里只是初始值：
    // 真正生效的尺寸由 begin_wheel_inner 每次唤起时按光标所在显示器重新下发。
    .inner_size(WINDOW_SIZE_LOGICAL, WINDOW_SIZE_LOGICAL)
    .resizable(false)
    .transparent(true)
    .decorations(false)
    .shadow(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .focusable(false)
    .visible(false)
    .background_color(tauri::webview::Color(0, 0, 0, 0))
    .build()
    .map_err(|e| format!("创建 quick-input-overlay 窗口失败: {}", e))?;
    if let Ok(hwnd) = win.hwnd() {
        OVERLAY_HWND.store(hwnd.0, Ordering::SeqCst);
    }
    Ok(())
}

/// 当前时间戳（毫秒）
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 转盘 overlay 窗口当前是否可见。用缓存 HWND + IsWindowVisible 判断，
/// 避免在钩子线程调用 get_webview_window 争用 Tauri 内部锁。
/// 当 QUICK_INPUT_ACTIVE 卡死而窗口不可见时，钩子应停止吞事件并允许 toggle 自愈复位。
pub fn wheel_visible() -> bool {
    let ptr = OVERLAY_HWND.load(Ordering::SeqCst);
    if ptr.is_null() {
        return false;
    }
    unsafe { IsWindowVisible(HWND(ptr)).as_bool() }
}

/// 指定物理坐标所在显示器的缩放比（1.0 = 100%）。
///
/// 直接问 Win32，而不是用 `win.scale_factor()`：tao 记的窗口缩放比只在窗口收到
/// `WM_DPICHANGED` 时才更新，而转盘窗口没有 `.position()`（建窗时按主显示器的缩放比定尺寸），
/// 之后每次触发都是在**隐藏状态**下被 `set_position` 搬到光标所在显示器 —— Windows 不会给
/// 隐藏窗口补这条消息。于是 tao 的缩放比和窗口物理尺寸都停在旧屏的值上，而 WebView2 的
/// `devicePixelRatio` 已经跟着新屏变化：CSS 视口 = 物理尺寸 / DPR 被压小，320px 的转盘溢出窗口，
/// 被裁成「正方形」（四角还被圆盘的弧线削掉）。按光标所在显示器取缩放比才能算对。
///
/// 取不到时返回 `None`，由调用方退回 `win.scale_factor()`。
fn scale_at_point(x: i32, y: i32) -> Option<f64> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.ok()?;
    // 调用失败已由 `?` 短路；这里再挡一次 0，避免把它当成有效缩放比（算出 0 尺寸的窗口）。
    if dpi_x == 0 {
        return None;
    }
    Some(dpi_x as f64 / 96.0)
}

/// 进入转盘模式：开启鼠标移动 emit，通知前端显示转盘。
/// mouse hook 的 WM_MOUSEMOVE 分支会查询 is_active() 决定是否 emit。
/// 健壮性：前置检查 overlay 窗口存在，且 emit 失败时回滚激活态，
/// 避免「窗口未就绪/事件丢失」导致 QUICK_INPUT_ACTIVE 卡在 true——
/// 那会使转盘不显示、鼠标点击被全局吞掉，且 toggle 永远误走「关闭」分支。
fn begin_wheel_inner(app: &tauri::AppHandle) {
    HOLD_CONFIRM_PENDING.store(false, Ordering::SeqCst);
    HOLD_CONFIRM_X.store(0, Ordering::SeqCst);
    HOLD_CONFIRM_Y.store(0, Ordering::SeqCst);
    // overlay 窗口不存在时 emit_to 必失败，提前终止避免无谓激活
    let Some(win) = app.get_webview_window("quick-input-overlay") else {
        crate::utils::logger::log("quick_input", "begin_wheel aborted: overlay window missing");
        QUICK_INPUT_ACTIVE.store(false, Ordering::SeqCst);
        CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
        return;
    };
    crate::utils::logger::log(
        "quick_input",
        &format!(
            "begin_wheel: overlay found, visible_before={}",
            wheel_visible()
        ),
    );
    // 顺手刷新 HWND 缓存：begin_wheel 已持有窗口句柄，若缓存过期（窗口重建等）
    // 会导致 wheel_visible() 误报不可见、toggle 误走自愈分支。
    if let Ok(hwnd) = win.hwnd() {
        OVERLAY_HWND.store(hwnd.0, Ordering::SeqCst);
    }
    let pos =
        crate::automation::get_mouse_position().unwrap_or(crate::automation::Point { x: 0, y: 0 });
    QUICK_INPUT_X.store(pos.x, Ordering::SeqCst);
    QUICK_INPUT_Y.store(pos.y, Ordering::SeqCst);
    let generation = QUICK_INPUT_GENERATION
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1);
    // 先写时间戳再置 active：避免并发 toggle_wheel 读到 active=true 时拿到上一次
    // 未复位的旧 ACTIVE_AT（可能是数小时前）而误判 stale 触发自愈。
    QUICK_INPUT_ACTIVE_AT.store(now_ms(), Ordering::SeqCst);
    QUICK_INPUT_ACTIVE.store(true, Ordering::SeqCst);
    // 开始时复位高亮，避免上一次会话的残留高亮被「按住唤起」模式在松开时误读
    CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
    // 复位刻度哨兵：新会话的第一个扇区必须能响，否则会与上一次会话的末位扇区比较而静音。
    SOUND_LAST_TICK_SECTOR.store(-2, Ordering::SeqCst);
    // 新会话从根级开始：清空上一次会话残留的父级扇区索引表。
    if let Ok(mut parents) = WHEEL_PARENTS.lock() {
        parents.clear();
    }
    // 后端先定位并显示窗口，避免前端事件监听尚未就绪导致转盘完全不出现。
    //
    // ⚠️ 尺寸必须在每次唤起时按「光标所在显示器」重算并下发：
    // 转盘窗口没有 .position()，建窗时按当时主显示器的缩放比算物理尺寸（100% 屏 → 320），
    // 之后一直在隐藏状态下被搬到光标所在显示器，而 Windows 不给隐藏窗口补 WM_DPICHANGED，
    // 于是窗口物理尺寸永远停在旧屏的值，WebView2 的 DPR 却已跟到新屏 —— 视口变小、
    // 转盘溢出被裁（表现就是"圆盘变正方形"）。详见 scale_at_point 与 WINDOW_SIZE_LOGICAL。
    let scale = scale_at_point(pos.x, pos.y).unwrap_or_else(|| win.scale_factor().unwrap_or(1.0));
    let side = (WINDOW_SIZE_LOGICAL * scale).round().max(1.0) as i32;
    let half = side / 2;
    crate::utils::logger::log(
        "quick_input",
        &format!(
            "begin_wheel: pos=({},{}) scale={} side={}",
            pos.x, pos.y, scale, side
        ),
    );
    // 顺序不能反：tao 的 set_outer_position 是在**调用线程直接** SetWindowPos（不经执行器），
    // 窗口跨屏引发的 WM_DPICHANGED 会在主线程上旋即处理完（tao 会按它记的逻辑尺寸重算一次
    // 窗口大小）；而 set_inner_size 是经执行器**排队**到主线程的，必然排在后面生效 ——
    // 这样最终尺寸一定等于这里下发的物理尺寸。
    if let Err(e) = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
        pos.x - half,
        pos.y - half,
    ))) {
        crate::utils::logger::log(
            "quick_input",
            &format!("begin_wheel: set position failed: {}", e),
        );
        QUICK_INPUT_ACTIVE.store(false, Ordering::SeqCst);
        CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
        let _ = win.hide();
        return;
    }
    // set_size 用物理尺寸（不经过窗口自身 DPI 换算），窗口左上角不变，中心正好落在光标上。
    if let Err(e) = win.set_size(tauri::PhysicalSize::new(side as u32, side as u32)) {
        // 尺寸下发失败不终止流程：转盘仍按老尺寸出现（可能被裁），由下一次唤起重试。
        crate::utils::logger::log(
            "quick_input",
            &format!("begin_wheel: set size failed: {}", e),
        );
    }
    if let Err(e) = win.set_always_on_top(true).and_then(|_| win.show()) {
        crate::utils::logger::log("quick_input", &format!("begin_wheel: show failed: {}", e));
        QUICK_INPUT_ACTIVE.store(false, Ordering::SeqCst);
        CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
        let _ = win.hide();
        return;
    }
    if let Err(e) = app.emit_to(
        "quick-input-overlay",
        "quick-input-start",
        serde_json::json!({ "x": pos.x, "y": pos.y, "generation": generation }),
    ) {
        // 窗口已经显示，事件失败时由前端状态查询补偿，不回滚 active。
        crate::utils::logger::log(
            "quick_input",
            &format!("begin_wheel start event failed: {}", e),
        );
    } else {
        crate::utils::logger::log(
            "quick_input",
            &format!("begin_wheel: start event emitted generation={}", generation),
        );
    }
    // 唤出音：放在窗口 show 成功之后。播放本身是另起线程，不会拖慢这里的时序。
    play_sound(crate::sound::Cue::Open, false);
}

pub fn begin_wheel(app: &tauri::AppHandle) {
    let Ok(_lifecycle) = WHEEL_LIFECYCLE_LOCK.lock() else {
        return;
    };
    begin_wheel_inner(app);
}

/// 退出转盘模式：停止鼠标移动 emit，通知前端确认/取消。
/// `selected_index` 为 None 表示未选中（鼠标在中心或无扇区），前端据此取消不输入。
fn end_wheel_inner(app: &tauri::AppHandle, selected_index: Option<usize>) {
    let generation = QUICK_INPUT_GENERATION.load(Ordering::SeqCst);
    QUICK_INPUT_ACTIVE.store(false, Ordering::SeqCst);
    HOLD_CONFIRM_PENDING.store(false, Ordering::SeqCst);
    HOLD_CONFIRM_X.store(0, Ordering::SeqCst);
    HOLD_CONFIRM_Y.store(0, Ordering::SeqCst);
    HOLD_RELEASE_PENDING.store(false, Ordering::SeqCst);
    // 结束也推进会话序号，使尚未完成的 start 查询无法复活已结束的转盘。
    QUICK_INPUT_GENERATION.fetch_add(1, Ordering::SeqCst);
    CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
    SOUND_LAST_TICK_SECTOR.store(-2, Ordering::SeqCst);
    if let Some(win) = app.get_webview_window("quick-input-overlay") {
        let _ = win.hide();
    }
    // 有选中项播「确认」，未选中（取消 / 鼠标停在死区）播「取消」——
    // 两者听感方向相反，用户在看不到转盘的那一刻也能靠声音确认这次操作算不算数。
    // 确认音在前端真正输入文本之前响，是「已选定」而非「已输入」的反馈。
    match selected_index {
        Some(_) => play_sound(crate::sound::Cue::Confirm, false),
        None => play_sound(crate::sound::Cue::Cancel, false),
    }
    let _ = app.emit_to(
        "quick-input-overlay",
        "quick-input-confirm",
        serde_json::json!({ "selectedIndex": selected_index, "generation": generation }),
    );
}

pub fn end_wheel(app: &tauri::AppHandle, selected_index: Option<usize>) {
    let Ok(_lifecycle) = WHEEL_LIFECYCLE_LOCK.lock() else {
        return;
    };
    end_wheel_inner(app, selected_index);
}

/// Cancel only the wheel generation that requested the cancellation. The
/// generation check must happen under the lifecycle lock together with the
/// state transition, otherwise a new wheel can start between the caller's
/// state read and the unconditional close.
pub fn cancel_wheel_if_generation(app: &tauri::AppHandle, generation: Option<u64>) {
    let Ok(_lifecycle) = WHEEL_LIFECYCLE_LOCK.lock() else {
        return;
    };
    let current = state();
    if current.active
        && generation
            .map(|value| value == current.generation)
            .unwrap_or(true)
    {
        end_wheel_inner(app, None);
    }
}

/// 按住模式松开触发键时请求前端按当前鼠标位置结算目标扇区。
/// 前端收到请求后会携带会话代次和最终索引调用 `confirm_hold_wheel`；在此之前
/// 保持会话活跃，避免鼠标移动高亮与 keyup 之间的异步 IPC 竞态。
pub fn request_hold_confirmation(app: &tauri::AppHandle) {
    if !is_active()
        || HOLD_CONFIRM_PENDING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
    {
        return;
    }
    let generation = QUICK_INPUT_GENERATION.load(Ordering::SeqCst);
    // 优先使用 keyup 瞬间保存的坐标；只有没有释放快照的兼容调用才读取当前坐标。
    let pos = if HOLD_RELEASE_PENDING.swap(false, Ordering::SeqCst) {
        crate::automation::Point {
            x: HOLD_RELEASE_X.load(Ordering::SeqCst),
            y: HOLD_RELEASE_Y.load(Ordering::SeqCst),
        }
    } else {
        crate::automation::get_mouse_position().unwrap_or(crate::automation::Point {
            x: QUICK_INPUT_X.load(Ordering::SeqCst),
            y: QUICK_INPUT_Y.load(Ordering::SeqCst),
        })
    };
    HOLD_CONFIRM_X.store(pos.x, Ordering::SeqCst);
    HOLD_CONFIRM_Y.store(pos.y, Ordering::SeqCst);
    if let Err(error) = app.emit_to(
        "quick-input-overlay",
        "quick-input-confirm-request",
        serde_json::json!({ "x": pos.x, "y": pos.y, "generation": generation }),
    ) {
        crate::utils::logger::log(
            "quick_input",
            &format!("hold confirmation request failed: {}", error),
        );
        end_wheel(app, None);
        return;
    }

    // WebView 初始化、事件监听器重建或前端异常时，确认事件可能无人处理。
    // 超时只取消当前代次且必须成功取走 pending 标记，不会干扰已完成的确认。
    let app_clone = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(HOLD_CONFIRM_TIMEOUT_MS));
        if QUICK_INPUT_GENERATION.load(Ordering::SeqCst) != generation
            || !is_active()
            || HOLD_CONFIRM_PENDING
                .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return;
        }
        end_wheel(&app_clone, None);
    });
}

/// 提交前端根据 keyup 时鼠标位置结算出的扇区。
/// 会话代次与 pending 标志共同防止过期确认结束下一次转盘会话。
///
/// 返回值：`true` 表示落在父级扇区上、会话保持且已通知前端换级展开；
/// `false` 表示会话已结束（叶子选中 / 取消 / 过期请求）。
pub fn confirm_hold_wheel(
    app: &tauri::AppHandle,
    generation: u64,
    selected_index: Option<usize>,
) -> bool {
    if generation != QUICK_INPUT_GENERATION.load(Ordering::SeqCst)
        || !is_active()
        || HOLD_CONFIRM_PENDING
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
    {
        return false;
    }
    if let Some(index) = selected_index {
        if wheel_parents().contains(&index) {
            // 按住模式在父级扇区松开：保持会话，前端换级进入子转盘。
            // 换级 = 新的扇区集合，刻度哨兵必须复位，否则换级后首个刻度音
            // 会与换级前的末位扇区比较而静默丢失。
            CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
            SOUND_LAST_TICK_SECTOR.store(-2, Ordering::SeqCst);
            play_sound(crate::sound::Cue::Tick, false);
            // 复查会话仍然有效（极端竞态下 toggle 恰好在此间关闭了转盘）
            if QUICK_INPUT_GENERATION.load(Ordering::SeqCst) != generation || !is_active() {
                return false;
            }
            return true;
        }
    }
    end_wheel(app, selected_index);
    false
}

/// 子级转盘返回上一级：保持会话与窗口可见，复位高亮与刻度哨兵。
/// 由前端在「死区点击 / Esc / 按住模式死区松开」且处于子级时调用；
/// 根级时前端直接走取消命令，不经这里。
/// 返回 `false` 表示会话已结束或代次不匹配，前端不应换级。
pub fn back_wheel(generation: u64) -> bool {
    let Ok(_lifecycle) = WHEEL_LIFECYCLE_LOCK.lock() else {
        return false;
    };
    if QUICK_INPUT_GENERATION.load(Ordering::SeqCst) != generation || !is_active() {
        return false;
    }
    // 按住模式的确认可能仍处于 pending（死区松开路径），一并复位防止超时线程收尾。
    HOLD_CONFIRM_PENDING.store(false, Ordering::SeqCst);
    HOLD_CONFIRM_X.store(0, Ordering::SeqCst);
    HOLD_CONFIRM_Y.store(0, Ordering::SeqCst);
    HOLD_RELEASE_PENDING.store(false, Ordering::SeqCst);
    CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
    // 换级 = 新的扇区集合，复位刻度哨兵（与会话边界同一契约）。
    SOUND_LAST_TICK_SECTOR.store(-2, Ordering::SeqCst);
    play_sound(crate::sound::Cue::Tick, false);
    true
}

/// 转盘模式下鼠标点击选中：退出转盘模式并通知前端。
/// 当前高亮扇区由前端持有（highlightedRef），因此这里只发点击信号，
/// 前端读到高亮项后执行输入并隐藏窗口，后端不再回传 index。
///
/// 两种例外**不结束会话**，交由前端裁决：
/// - 死区点击（highlight = -1）：子级时前端按「返回上一级」处理，根级时前端调取消命令；
/// - 父级扇区点击（索引在 WHEEL_PARENTS 中）：前端换级进入子转盘。
pub fn confirm_by_click(app: &tauri::AppHandle, generation: u64) {
    let Ok(_lifecycle) = WHEEL_LIFECYCLE_LOCK.lock() else {
        return;
    };
    if QUICK_INPUT_GENERATION.load(Ordering::SeqCst) != generation
        || !is_active()
        || !wheel_visible()
    {
        return;
    }
    let click_highlight = CURRENT_HIGHLIGHT.load(Ordering::SeqCst);
    if click_highlight < 0 {
        // 死区点击：保持会话。前端按当前层级决定返回上级还是取消。
        let _ = app.emit_to(
            "quick-input-overlay",
            "quick-input-click",
            serde_json::json!({ "generation": generation, "deadZone": true }),
        );
        return;
    }
    if wheel_parents().contains(&(click_highlight as usize)) {
        // 父级扇区点击：保持会话，前端换级进入子转盘。
        // 换级 = 新的扇区集合，刻度哨兵必须复位（与会话边界同一契约）。
        CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
        SOUND_LAST_TICK_SECTOR.store(-2, Ordering::SeqCst);
        play_sound(crate::sound::Cue::Tick, false);
        let _ = app.emit_to(
            "quick-input-overlay",
            "quick-input-click",
            serde_json::json!({ "generation": generation, "expand": true }),
        );
        return;
    }
    QUICK_INPUT_ACTIVE.store(false, Ordering::SeqCst);
    HOLD_CONFIRM_PENDING.store(false, Ordering::SeqCst);
    HOLD_CONFIRM_X.store(0, Ordering::SeqCst);
    HOLD_CONFIRM_Y.store(0, Ordering::SeqCst);
    HOLD_RELEASE_PENDING.store(false, Ordering::SeqCst);
    // 走到这里必为叶子点击（highlight ≥ 0）：直接播确认音。
    QUICK_INPUT_GENERATION.fetch_add(1, Ordering::SeqCst);
    CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
    SOUND_LAST_TICK_SECTOR.store(-2, Ordering::SeqCst);
    if let Some(win) = app.get_webview_window("quick-input-overlay") {
        let _ = win.hide();
    }
    play_sound(crate::sound::Cue::Confirm, false);
    let _ = app.emit_to(
        "quick-input-overlay",
        "quick-input-click",
        serde_json::json!({ "generation": generation }),
    );
}

/// 点击切换转盘：当前已激活则关闭（取消），否则打开。供触发键的按键事件与前端点击唤起共用。
/// 自愈：若 active 已置位但转盘窗口持续不可见（上一次 begin_wheel 的 emit 丢失/失败），
/// 先复位再重新激活，避免 toggle 误走「关闭」分支导致转盘永远无法唤起。
/// 仅当 active 持续超过 WHEEL_HEAL_AFTER_MS 且窗口仍不可见才判定为卡死，
/// 避免误伤「刚触发、窗口正在 show」窗口期内的快速二次触发（应正常走关闭分支）。
pub fn toggle_wheel(app: &tauri::AppHandle) {
    let Ok(_lifecycle) = WHEEL_LIFECYCLE_LOCK.lock() else {
        return;
    };
    if is_active() {
        let stale = now_ms().saturating_sub(QUICK_INPUT_ACTIVE_AT.load(Ordering::SeqCst))
            >= WHEEL_HEAL_AFTER_MS;
        if !wheel_visible() && stale {
            crate::utils::logger::log(
                "quick_input",
                "toggle_wheel: active but wheel not visible, self-healing",
            );
            QUICK_INPUT_ACTIVE.store(false, Ordering::SeqCst);
            CURRENT_HIGHLIGHT.store(-1, Ordering::SeqCst);
            begin_wheel_inner(app);
            return;
        }
        end_wheel_inner(app, None);
    } else {
        begin_wheel_inner(app);
    }
}

// ─── 剪贴板历史（内存环形缓冲 + 本地文件持久化） ─────────────────

/// 快速输入工具是否启用（运行时状态，由启动初始化与 `set_quick_input_enabled` 同步）。
///
/// 剪贴板历史属于该工具的一部分：「记录剪贴板历史」开关只在工具启用时才有意义。
/// 用户关掉整个工具后必须停止收集，否则后台仍会把复制的文本加密写入本地历史文件，
/// 与用户「已关闭」的认知相悖。
///
/// 默认 `true`：监听线程在启动初始化（会按配置写入真实值）之后才启动，
/// 默认值只覆盖这段空窗期；保持 `true` 也让不经过初始化的调用方（如测试）行为不变。
static TOOL_ENABLED: AtomicBool = AtomicBool::new(true);

/// 同步快速输入工具的启用状态到运行时。
pub fn set_tool_enabled(enabled: bool) {
    TOOL_ENABLED.store(enabled, Ordering::SeqCst);
}

/// 快速输入工具当前是否启用。
pub fn is_tool_enabled() -> bool {
    TOOL_ENABLED.load(Ordering::SeqCst)
}

/// 历史记录的绝对上限，避免配置异常导致无限增长。
pub const HISTORY_MAX: usize = 20;
/// 新安装或旧配置缺少该字段时的默认保留条数。
pub const HISTORY_DEFAULT_LIMIT: usize = 5;

/// 当前配置的历史保留条数，最新记录优先展示。0 表示停用历史记录。
static HISTORY_LIMIT: AtomicUsize = AtomicUsize::new(HISTORY_DEFAULT_LIMIT);
static HISTORY_ENABLED: AtomicBool = AtomicBool::new(true);

/// 单条历史记录
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardHistoryItem {
    /// 截断后的预览文本（供 UI 展示）
    pub preview: String,
    /// 完整文本（选中后输入此字段）
    pub text: String,
    /// 是否收藏：收藏项固定在历史列表最前，且不被滚动保留条数裁剪。
    /// `#[serde(default)]` 保证旧版持久化文件（无该字段）升级后仍可正常读取。
    #[serde(default)]
    pub favorite: bool,
}

/// 内存中的历史缓冲（最新追加在末尾，展示时倒序取用）。
/// 收藏项不参与滚动裁剪：裁剪只移除最旧的非收藏项，收藏项保留到上限 HISTORY_MAX。
static HISTORY: Mutex<Vec<ClipboardHistoryItem>> = Mutex::new(Vec::new());

/// 历史文件加载时发现的问题。`readonly` 为 true 表示磁盘上的历史文件可能完好
/// 但读不出来，此时禁止写回：否则内存里的空历史会把用户的整份剪贴板记录覆盖掉。
/// 损坏已备份等提示不阻止写入。
static HISTORY_LOAD_ISSUE: Mutex<Option<crate::utils::storage::LoadIssue>> = Mutex::new(None);

/// 历史文件的读取结果。
enum HistoryLoad {
    /// 文件不存在：首次使用，按空历史开始并允许写入。
    Missing,
    /// 成功读到内容。
    Loaded(Vec<ClipboardHistoryItem>),
    /// 内容损坏（hex / 解密 / 解析失败）：原文件已尽力旁置备份，可从空历史继续。
    /// 携带展示给用户的备份提示。
    Corrupt(String),
    /// 文件存在但读不出来（占用 / 权限 / IO）：必须拒绝写回。
    Failed(String),
}

/// 预览文本最大长度
const PREVIEW_MAX: usize = 60;

/// 历史记录文件路径（应用数据目录 levitaire 下，与 config.json 同级）。
/// 文件内容为 DPAPI 加密后 hex 编码的 JSON 数组，避免剪贴板文本明文落盘。
#[cfg(not(test))]
static HISTORY_PATH: OnceLock<PathBuf> = OnceLock::new();

/// 串行化历史文件的写入与删除，避免并发操作同一临时文件导致竞态
/// （与 config 模块的 CONFIG_SAVE_LOCK 同理）。
#[cfg(not(test))]
static HISTORY_SAVE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[cfg(not(test))]
fn history_save_lock() -> &'static Mutex<()> {
    HISTORY_SAVE_LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(not(test))]
fn history_path() -> PathBuf {
    HISTORY_PATH
        .get_or_init(|| {
            let data_dir = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
            let app_dir = data_dir.join("levitaire");
            let _ = std::fs::create_dir_all(&app_dir);
            app_dir.join("clipboard_history.json")
        })
        .clone()
}

/// 测试环境固定历史路径：隔离到临时目录，避免测试误触碰真实用户历史文件。
#[cfg(test)]
fn history_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "levitaire_test_history_{}.json",
        std::process::id()
    ))
}

/// 启动时从本地文件恢复剪贴板历史。文件不存在、解析失败或解密失败时
/// 保持当前（默认空）历史，不影响正常启动；只有「文件存在但读不出来」会
/// 进入只读，禁止后续保存覆盖原文件。
pub fn load_history() {
    if !get_history_enabled() || get_history_limit() == 0 {
        // 已停用 / 不保留历史：即使文件删除失败也不能把旧记录（含收藏项）读回来
        if clear_history().is_err() {
            clear_history_memory();
        }
        return;
    }
    let (items, issue) = match load_history_checked(&history_path()) {
        HistoryLoad::Loaded(items) => (items, None),
        HistoryLoad::Missing => (Vec::new(), None),
        HistoryLoad::Corrupt(message) => (
            Vec::new(),
            Some(crate::utils::storage::LoadIssue::info(message)),
        ),
        HistoryLoad::Failed(message) => (
            Vec::new(),
            Some(crate::utils::storage::LoadIssue::readonly(message)),
        ),
    };
    if let Ok(mut flag) = HISTORY_LOAD_ISSUE.lock() {
        *flag = issue;
    }
    if let Ok(mut hist) = HISTORY.lock() {
        *hist = items;
    }
}

/// 启动时应用配置中的历史开关与保留条数。
/// 与运行时的设置命令不同：即使旧文件清理失败也要保持配置状态（停用 / 0 档），
/// 避免本会话继续记录或把旧历史读回来；同时记下只读提示，后续重新启用时会先重试清空。
pub fn init_history_settings(enabled: bool, limit: usize) {
    HISTORY_ENABLED.store(enabled, Ordering::SeqCst);
    let limit = limit.min(HISTORY_MAX);
    HISTORY_LIMIT.store(limit, Ordering::SeqCst);
    if !enabled || limit == 0 {
        if let Err(error) = clear_history() {
            clear_history_memory();
            if let Ok(mut flag) = HISTORY_LOAD_ISSUE.lock() {
                *flag = Some(crate::utils::storage::LoadIssue::readonly(error));
            }
        }
    }
}

/// 设置历史保留条数，并立即裁剪内存及磁盘中的旧记录。
/// 值由命令层校验到 HISTORY_MAX 以内；这里再次保护，避免其他调用方传入异常值。
/// 失败（例如删除旧文件失败）时不改动保留条数与内存历史，调用方据此回滚界面与配置。
pub fn set_history_limit(limit: usize) -> Result<(), String> {
    let limit = limit.min(HISTORY_MAX);
    let previous = HISTORY_LIMIT.load(Ordering::SeqCst);

    if limit == 0 {
        if previous == 0 {
            return Ok(());
        }
        // 0 = 不保留任何历史，连同收藏项一并清除（用户显式停用）。
        HISTORY_LIMIT.store(0, Ordering::SeqCst);
        if let Err(error) = clear_history() {
            HISTORY_LIMIT.store(previous, Ordering::SeqCst);
            return Err(error);
        }
        return Ok(());
    }

    if previous == 0 {
        // 0 档期间清空失败可能残留旧文件：恢复保留历史前先清掉，避免旧记录复活
        clear_history()?;
    }
    HISTORY_LIMIT.store(limit, Ordering::SeqCst);

    let mut changed = false;
    if let Ok(mut hist) = HISTORY.lock() {
        let before = hist.len();
        trim_history(&mut hist);
        changed = hist.len() != before;
    }

    if changed {
        #[cfg(not(test))]
        save_history();
    }
    Ok(())
}

/// 按保留条数裁剪历史缓冲（内存顺序：最旧在前、最新在后）。
/// - 非收藏项从最旧开始裁剪，使其数量不超过 `limit`；
/// - 收藏项不受保留条数限制（用户固定的常用片段不被滚动窗口挤出），
///   仅受整体上限 HISTORY_MAX 约束。
fn trim_history(hist: &mut Vec<ClipboardHistoryItem>) {
    let limit = get_history_limit();
    while hist.iter().filter(|item| !item.favorite).count() > limit {
        // 从最旧的非收藏项开始移除，收藏项尽可能保留
        if let Some(idx) = hist.iter().position(|item| !item.favorite) {
            hist.remove(idx);
        } else {
            break;
        }
    }
    // 防御性整体上限：全部为收藏项时也只保留最近 HISTORY_MAX 条
    while hist.len() > HISTORY_MAX {
        if let Some(idx) = hist.iter().position(|item| !item.favorite) {
            hist.remove(idx);
        } else {
            hist.remove(0);
        }
    }
}

/// 获取当前历史保留条数。
pub fn get_history_limit() -> usize {
    HISTORY_LIMIT.load(Ordering::SeqCst)
}

pub fn get_history_enabled() -> bool {
    HISTORY_ENABLED.load(Ordering::SeqCst)
}

/// Enable or disable clipboard history. Disabling also removes existing data.
/// 失败时保持原开关状态与内存历史不变；重新启用前会先清理停用期间可能残留的旧文件。
pub fn set_history_enabled(enabled: bool) -> Result<(), String> {
    let previous = HISTORY_ENABLED.load(Ordering::SeqCst);
    if enabled == previous {
        return Ok(());
    }
    if enabled {
        clear_history()?;
        HISTORY_ENABLED.store(true, Ordering::SeqCst);
        return Ok(());
    }
    HISTORY_ENABLED.store(false, Ordering::SeqCst);
    if let Err(error) = clear_history() {
        HISTORY_ENABLED.store(previous, Ordering::SeqCst);
        return Err(error);
    }
    Ok(())
}

/// 读取并解密历史文件，过滤空文本后裁剪到 HISTORY_MAX 上限。
/// 任何失败（文件缺失/损坏/解密失败）都返回空 Vec，不 panic。
/// 仅供测试使用：不产生备份等副作用。
#[cfg(test)]
fn load_history_from(path: &Path) -> Vec<ClipboardHistoryItem> {
    match std::fs::read_to_string(path) {
        Ok(content) => parse_history(&content).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// 读取历史文件并区分失败类型，供启动加载使用。
///
/// - 文件不存在 / 内容损坏：可从空历史继续（损坏文件先旁置备份）；
/// - 读取失败（占用 / 权限 / IO）：原文件可能完好，返回原因并进入只读。
fn load_history_checked(path: &Path) -> HistoryLoad {
    let content = match crate::utils::storage::read_file(path, "剪贴板历史文件") {
        crate::utils::storage::ReadFile::Read(content) => content,
        crate::utils::storage::ReadFile::Missing => return HistoryLoad::Missing,
        crate::utils::storage::ReadFile::Corrupt => {
            return corrupt_fallback(path, "历史文件不是合法 UTF-8")
        }
        crate::utils::storage::ReadFile::Failed { message } => return HistoryLoad::Failed(message),
    };
    match parse_history(&content) {
        Some(items) => HistoryLoad::Loaded(items),
        None => corrupt_fallback(path, "历史文件无法解密或解析"),
    }
}

/// 内容损坏时先把原文件旁置备份，再从空历史开始。
/// 备份失败时原文件仍占着原路径，必须改为只读。
fn corrupt_fallback(path: &Path, detail: &str) -> HistoryLoad {
    match crate::utils::storage::backup_corrupt_file(path, "剪贴板历史文件") {
        Ok(backup) => {
            crate::utils::logger::log(
                "quick_input",
                &format!("{detail}，已备份: {}", backup.display()),
            );
            let backup_name = backup
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| backup.display().to_string());
            HistoryLoad::Corrupt(format!(
                "剪贴板历史文件内容损坏，已备份为 {backup_name}，本次从空历史开始"
            ))
        }
        Err(message) => HistoryLoad::Failed(message),
    }
}

/// 解密并解析历史文件内容；任一步失败返回 `None`。
fn parse_history(content: &str) -> Option<Vec<ClipboardHistoryItem>> {
    let bytes = match crate::utils::crypto::from_hex(content.trim()) {
        Ok(b) => b,
        Err(e) => {
            crate::utils::logger::log("quick_input", &format!("历史文件 hex 解码失败: {}", e));
            return None;
        }
    };
    let plaintext = match crate::utils::crypto::decrypt(&bytes) {
        Ok(p) => p,
        Err(e) => {
            crate::utils::logger::log("quick_input", &format!("历史文件解密失败: {}", e));
            return None;
        }
    };
    match serde_json::from_slice::<Vec<ClipboardHistoryItem>>(&plaintext) {
        Ok(mut items) => {
            items.retain(|i| !i.text.is_empty());
            // 历史按最旧到最新保存；只合并连续相同文本，保留非相邻重复项。
            items.dedup_by(|current, previous| current.text == previous.text);
            // 按保留条数裁剪：收藏项不受保留条数限制，仅受 HISTORY_MAX 上限约束。
            trim_history(&mut items);
            Some(items)
        }
        Err(e) => {
            crate::utils::logger::log("quick_input", &format!("历史文件解析失败: {}", e));
            None
        }
    }
}

/// 历史文件当前是否允许写回。启动时读取失败会设置只读原因，直到文件可删除
/// （用户显式清空）或重启应用。
fn history_write_allowed() -> bool {
    HISTORY_LOAD_ISSUE
        .lock()
        .map(|issue| issue.as_ref().map_or(true, |issue| !issue.is_readonly()))
        .unwrap_or(true)
}

/// 历史文件加载时发现的问题（供设置页提示）。`None` 表示正常。
pub fn history_storage_notice() -> Option<String> {
    HISTORY_LOAD_ISSUE
        .lock()
        .ok()
        .and_then(|issue| issue.as_ref().map(|issue| issue.message.clone()))
}

/// 将内存历史序列化、DPAPI 加密后原子写入文件（临时文件 + rename）。
/// 持 HISTORY_SAVE_LOCK 将「克隆快照 + 写盘」作为一个整体串行化：
/// - 防止两个并发保存用旧快照覆盖新内容；
/// - 防止与 clear_history 的删除操作竞态。
///
/// 测试环境不落盘（push_history 在 cfg(not(test)) 下调用），故该函数仅编译进非测试构建。
#[cfg(not(test))]
fn save_history() {
    let _guard = history_save_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 启动时历史文件读不出来：原文件可能完好，内存里的空历史绝不能写回覆盖它。
    if !history_write_allowed() {
        return;
    }
    let items = HISTORY.lock().map(|h| h.clone()).unwrap_or_default();
    if let Err(e) = save_history_to(&history_path(), &items) {
        crate::utils::logger::log("quick_input", &format!("保存剪贴板历史失败: {}", e));
    }
}

/// 序列化 + DPAPI 加密 + 原子写文件；返回 Result 便于测试。
/// 本函数不自行加锁，并发安全由调用方保证（生产经 save_history 持 HISTORY_SAVE_LOCK 调用）。
fn save_history_to(path: &Path, items: &[ClipboardHistoryItem]) -> Result<(), String> {
    let plaintext = serde_json::to_vec(items).map_err(|e| format!("序列化失败: {}", e))?;
    let encrypted =
        crate::utils::crypto::encrypt(&plaintext).map_err(|e| format!("DPAPI 加密失败: {}", e))?;
    let content = crate::utils::crypto::to_hex(&encrypted);
    let temp_path = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&temp_path, content).map_err(|e| format!("写入临时文件失败: {}", e))?;
    if let Err(e) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!("替换历史文件失败: {}", e));
    }
    Ok(())
}

/// 由 clipboard listener 在检测到剪贴板文本变化后调用，追加到历史。
/// 去重：仅与最近一条（相邻项）相同则跳过；非相邻重复项仍会保留。
/// 内存更新后持久化到本地文件。
/// 测试环境跳过落盘，避免污染真实用户数据。
///
/// ⚠️ 快速输入工具停用时直接返回：历史是该工具的功能，用户关闭工具即表示
/// 不再需要收集，不能仅凭「记录剪贴板历史」开关继续在后台落盘。
pub fn push_history(text: &str) {
    if !is_tool_enabled() || !get_history_enabled() || text.is_empty() || get_history_limit() == 0 {
        return;
    }
    let preview = if text.chars().count() > PREVIEW_MAX {
        let truncated: String = text.chars().take(PREVIEW_MAX).collect();
        format!("{}…", truncated)
    } else {
        text.to_string()
    };
    let item = ClipboardHistoryItem {
        preview,
        text: text.to_string(),
        favorite: false,
    };
    let mut changed = false;
    if let Ok(mut hist) = HISTORY.lock() {
        // Re-check after acquiring the lock so a concurrent disable cannot append a record.
        // 工具开关同样复查：停用与这次写入并发时，以后到者为准，不留下一条停用后的记录。
        if !get_history_enabled() || !is_tool_enabled() {
            return;
        }
        // 与最近一条相同则跳过
        if hist.last().map(|i| i.text == item.text).unwrap_or(false) {
            return;
        }
        hist.push(item);
        // 收藏项固定不裁剪；仅压缩超出的非收藏项
        trim_history(&mut hist);
        changed = true;
    }
    if changed {
        #[cfg(not(test))]
        save_history();
    }
}

/// 获取历史记录快照（前端转盘展示用，最新在前）。
/// 收藏项固定在列表最前（同样按新→旧排序），其后为普通最近记录。
pub fn get_history() -> Vec<ClipboardHistoryItem> {
    if !get_history_enabled() {
        return Vec::new();
    }
    HISTORY
        .lock()
        .map(|h| {
            let newest_first: Vec<ClipboardHistoryItem> = h.iter().rev().cloned().collect();
            // partition 保持稳定：各自内部仍为最新→最旧
            let (mut favorites, recents): (Vec<_>, Vec<_>) =
                newest_first.into_iter().partition(|item| item.favorite);
            favorites.extend(recents);
            favorites
        })
        .unwrap_or_default()
}

/// 删除某一条（含同文本）历史记录。收藏项同样被删除。
/// 返回是否确有删除。删除后内存为空时连历史文件一并移除；文件删除失败时恢复内存并返回错误。
pub fn remove_history_item(text: &str) -> Result<bool, String> {
    let (removed, empty, original) = match HISTORY.lock() {
        Ok(mut hist) => {
            let original = hist.clone();
            let before = hist.len();
            hist.retain(|item| item.text != text);
            (hist.len() != before, hist.is_empty(), original)
        }
        Err(_) => (false, false, Vec::new()),
    };
    if removed {
        if empty {
            if let Err(error) = clear_history() {
                // 文件没能删掉：恢复内存列表，保持界面与磁盘一致
                if let Ok(mut hist) = HISTORY.lock() {
                    *hist = original;
                }
                return Err(error);
            }
        } else {
            #[cfg(not(test))]
            save_history();
        }
    }
    Ok(removed)
}

/// 收藏 / 取消收藏某条历史记录（按文本精确匹配，同文本记录状态一致）。
/// 返回是否发生了状态变化。
pub fn set_history_favorite(text: &str, favorite: bool) -> bool {
    let mut changed = false;
    if let Ok(mut hist) = HISTORY.lock() {
        for item in hist.iter_mut() {
            if item.text == text && item.favorite != favorite {
                item.favorite = favorite;
                changed = true;
            }
        }
        // 取消收藏后立即把溢出窗口的非收藏项裁掉，保证列表即时回到保留条数以内
        if changed {
            trim_history(&mut hist);
        }
    }
    if changed {
        #[cfg(not(test))]
        save_history();
    }
    changed
}

/// 清空历史并删除本地历史文件。
/// 无条件删除文件（即使内存历史已为空也清除残留），确保清空后重启不会恢复旧历史。
/// 文件删除失败时返回错误且保持内存历史不变，避免界面显示已清空、重启后旧记录又回来。
pub fn clear_history() -> Result<(), String> {
    #[cfg(not(test))]
    {
        let _guard = history_save_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 删除文件与清空内存必须在同一把锁内：否则并发保存会拿旧快照把刚清掉的
        // 历史重新写回文件。
        if let Err(error) = remove_history_file(&history_path()) {
            // 删除失败说明原文件可能仍完好：保持内存与只读状态不动，便于用户解除占用后重试。
            return Err(error);
        }
        if let Ok(mut h) = HISTORY.lock() {
            h.clear();
        }
        // 确认文件已不存在才解除只读。
        if let Ok(mut flag) = HISTORY_LOAD_ISSUE.lock() {
            *flag = None;
        }
        Ok(())
    }
    #[cfg(test)]
    {
        if let Ok(mut h) = HISTORY.lock() {
            h.clear();
        }
        // 测试环境不落盘，直接解除只读。
        if let Ok(mut flag) = HISTORY_LOAD_ISSUE.lock() {
            *flag = None;
        }
        Ok(())
    }
}

/// 仅清空内存中的历史缓冲（不触碰磁盘文件与只读状态）。
fn clear_history_memory() {
    if let Ok(mut h) = HISTORY.lock() {
        h.clear();
    }
}

/// 删除历史文件；成功或文件本就不存在都返回 `Ok(())`，删除失败返回错误原因。
fn remove_history_file(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            let message = format!("删除剪贴板历史文件失败: {error}");
            crate::utils::logger::log("quick_input", &message);
            Err(message)
        }
    }
}

// ─── 文本输入（写剪贴板 + 模拟 Ctrl+V + 恢复原内容） ─────────────

/// 是否有粘贴线程正在执行（防止快速连续选中时多个线程对同一剪贴板互踩）
static PASTE_INFLIGHT: AtomicBool = AtomicBool::new(false);

/// 逐字符注入的上限。多行/超长内容改走剪贴板，避免终端把换行当成提交，
/// 也避免 SendInput 一次生成过多键盘事件。
const DIRECT_INPUT_MAX_UTF16: usize = 4096;

/// 将文本输入到当前焦点输入框：优先直接注入 Unicode 文本，必要时回退到纯文本粘贴。
/// 回退在独立线程执行，避免阻塞 hook；粘贴后短暂等待再恢复原剪贴板文本。
/// 若上一次粘贴仍在进行，本次请求直接丢弃，避免并发线程竞争同一剪贴板导致状态错乱。
pub fn type_text_async(text: String) {
    if PASTE_INFLIGHT.swap(true, Ordering::SeqCst) {
        crate::utils::logger::log("quick_input", "paste already in-flight, drop request");
        return;
    }
    let target_hwnd = unsafe { crate::automation::clipboard_selection::foreground_window_handle() };
    if target_hwnd == 0 {
        PASTE_INFLIGHT.store(false, Ordering::SeqCst);
        crate::utils::logger::log("quick_input", "no foreground target; skip input");
        return;
    }
    let terminal_target =
        unsafe { crate::automation::clipboard_selection::foreground_is_terminal_like() };
    std::thread::spawn(move || {
        let _guard = PasteGuard;
        if unsafe { crate::automation::clipboard_selection::foreground_window_handle() }
            != target_hwnd
        {
            crate::utils::logger::log("quick_input", "foreground target changed; skip input");
            return;
        }
        // 主路径直接注入 Unicode 文本，不修改剪贴板，也不会触发目标程序对 Ctrl+V 的特殊语义。
        let utf16_len = text.encode_utf16().count();
        let has_newline = text.bytes().any(|b| b == b'\r' || b == b'\n');
        // 终端优先走其稳定的纯文本粘贴快捷键；普通控件的短单行文本才逐字注入。
        let use_clipboard_fallback =
            terminal_target || utf16_len > DIRECT_INPUT_MAX_UTF16 || has_newline;
        if !use_clipboard_fallback {
            match unsafe { crate::automation::clipboard_selection::simulate_unicode_text(&text) } {
                crate::automation::clipboard_selection::UnicodeInputResult::Complete => {
                    crate::utils::logger::log(
                        "quick_input",
                        &format!("text injected directly: {} UTF-16 units", utf16_len),
                    );
                    return;
                }
                crate::automation::clipboard_selection::UnicodeInputResult::Partial => {
                    // 部分事件已经进入目标窗口，不能再发送完整文本，否则会重复输入。
                    crate::utils::logger::log(
                        "quick_input",
                        "Unicode input partially sent; skip clipboard retry",
                    );
                    return;
                }
                crate::automation::clipboard_selection::UnicodeInputResult::Failed => {}
            }
        }
        use crate::automation::clipboard_selection::ClipboardWriteOutcome;
        // 采集完整剪贴板快照（文本、图片、文件列表、富文本等全部格式），
        // 粘贴完成后原样写回，不能只保留纯文本和位图。
        let Some(snapshot) =
            (unsafe { crate::automation::clipboard_selection::capture_clipboard_snapshot() })
        else {
            crate::utils::logger::log(
                "quick_input",
                "capture clipboard snapshot failed; skip input",
            );
            return;
        };
        if unsafe { crate::automation::clipboard_selection::clipboard_sequence_number() }
            != snapshot.sequence
            || unsafe { crate::automation::clipboard_selection::foreground_window_handle() }
                != target_hwnd
        {
            crate::utils::logger::log(
                "quick_input",
                "target or clipboard changed before write; skip input",
            );
            return;
        }
        // 在持有剪贴板锁时再次校验快照序号后才写入目标文本
        let write_sequence = match unsafe {
            crate::automation::clipboard_selection::set_clipboard_text_pub(&text, snapshot.sequence)
        } {
            ClipboardWriteOutcome::Written(sequence) => sequence,
            ClipboardWriteOutcome::Untouched => {
                crate::utils::logger::log(
                    "quick_input",
                    "set_clipboard_text failed or clipboard changed; skip input",
                );
                return;
            }
            ClipboardWriteOutcome::Emptied(sequence) => {
                crate::utils::logger::log("quick_input", "set_clipboard_text failed");
                unsafe {
                    // 清空成功后写入失败：此时剪贴板应为空（不是目标文本），
                    // 恢复守卫必须按「空内容」校验，否则会误判被改写而拒绝恢复。
                    crate::automation::clipboard_selection::restore_clipboard_snapshot(
                        &snapshot,
                        sequence,
                        Some(""),
                    );
                }
                return;
            }
        };
        if unsafe { crate::automation::clipboard_selection::foreground_window_handle() }
            != target_hwnd
        {
            if unsafe { crate::automation::clipboard_selection::clipboard_sequence_number() }
                == write_sequence
            {
                unsafe {
                    crate::automation::clipboard_selection::restore_clipboard_snapshot(
                        &snapshot,
                        write_sequence,
                        Some(text.as_str()),
                    );
                }
            }
            crate::utils::logger::log("quick_input", "target changed before paste; skip input");
            return;
        }
        // 短暂等待剪贴板就绪
        std::thread::sleep(std::time::Duration::from_millis(40));
        // 终端使用纯文本粘贴；普通输入框保留 Ctrl+V 兼容路径。
        let pasted = if terminal_target {
            unsafe { crate::automation::clipboard_selection::simulate_text_paste() }
        } else {
            unsafe { crate::automation::clipboard_selection::simulate_paste_preserving_modifiers() }
        };
        if !pasted {
            crate::utils::logger::log("quick_input", "clipboard paste shortcut failed");
        }
        // 等待目标应用处理粘贴
        std::thread::sleep(std::time::Duration::from_millis(120));
        // 用户在等待期间复制了新内容时不恢复，避免覆盖用户的最新剪贴板。
        let unchanged = unsafe {
            crate::automation::clipboard_selection::clipboard_sequence_number() == write_sequence
        };
        if !unchanged {
            crate::utils::logger::log(
                "quick_input",
                "clipboard changed during paste; skip restoration",
            );
        } else {
            let restored = unsafe {
                crate::automation::clipboard_selection::restore_clipboard_snapshot(
                    &snapshot,
                    write_sequence,
                    Some(text.as_str()),
                )
            };
            if !restored {
                crate::utils::logger::log("quick_input", "clipboard restoration failed");
            }
        }
    });

    /// RAII 守卫：线程结束（无论路径）时复位进行中标志
    struct PasteGuard;
    impl Drop for PasteGuard {
        fn drop(&mut self) {
            PASTE_INFLIGHT.store(false, Ordering::SeqCst);
        }
    }
}

// ─── 触发键名 ⇄ vk_code 转换 ────────────────────────────────────

/// 判断某个解析出的触发键是否会在日常输入中被频繁按压（字母、数字、编辑/导航区，
/// 空格/回车/制表/退格/Esc 等）。这类键被设为触发键后会被全局吞掉，影响所有程序的
/// 文本输入，故应避免让用户选作触发键。功能键（F1-F12）与锁定键（CapsLock 等）不在其中。
pub fn is_dangerous_trigger_vk(vk: u16) -> bool {
    // 字母 A-Z（0x41..0x5A）、数字 0-9（0x30..0x39）
    if (0x41..=0x5A).contains(&vk) || (0x30..=0x39).contains(&vk) {
        return true;
    }
    // 编辑/导航区与空键、回车、制表、退格、Esc；方向键
    matches!(
        vk,
        0x20 | 0x0D
            | 0x09
            | 0x08
            | 0x1B
            | 0x2D
            | 0x2E
            | 0x24
            | 0x23
            | 0x21
            | 0x22
            | 0x25
            | 0x26
            | 0x27
            | 0x28
    )
}

/// 将触发键名解析为 vk_code。返回 None 表示无法识别。
///
/// 键名不区分大小写，返回 Windows 虚拟键码（VK）；无法识别的键返回 None。
/// 支持按键：字母 A-Z、数字 0-9、F1-F12、方向键、Home/End/PageUp/PageDown、
/// Insert/Delete、Space、Enter、Tab、Backspace、Esc，以及 CapsLock/ScrollLock/Pause/NumLock 等锁定键。
pub fn parse_trigger_key(name: &str) -> Option<u16> {
    let lower = name.trim().to_lowercase();
    // 锁定键 / 功能键
    match lower.as_str() {
        "capslock" | "caps" | "capital" => return Some(0x14), // VK_CAPITAL
        "scroll" | "scrolllock" => return Some(0x91),         // VK_SCROLL
        "pause" => return Some(0x13),                         // VK_PAUSE
        "numlock" => return Some(0x90),                       // VK_NUMLOCK
        "space" | "spacebar" => return Some(0x20),            // VK_SPACE
        "enter" | "return" => return Some(0x0D),              // VK_RETURN
        "tab" => return Some(0x09),                           // VK_TAB
        "backspace" => return Some(0x08),                     // VK_BACK
        "esc" | "escape" => return Some(0x1B),                // VK_ESCAPE
        "insert" | "ins" => return Some(0x2D),                // VK_INSERT
        "delete" | "del" => return Some(0x2E),                // VK_DELETE
        "home" => return Some(0x24),                          // VK_HOME
        "end" => return Some(0x23),                           // VK_END
        "pageup" | "pgup" => return Some(0x21),               // VK_PRIOR
        "pagedown" | "pgdn" => return Some(0x22),             // VK_NEXT
        "left" => return Some(0x25),                          // VK_LEFT
        "up" => return Some(0x26),                            // VK_UP
        "right" => return Some(0x27),                         // VK_RIGHT
        "down" => return Some(0x28),                          // VK_DOWN
        _ => {}
    }
    // F1..F12
    if let Some(n) = lower.strip_prefix('f') {
        if let Ok(num) = n.parse::<u32>() {
            if (1..=12).contains(&num) {
                return Some(0x6F + num as u16); // VK_F1 = 0x70
            }
        }
    }
    // 字母键 A-Z（VK_A = 0x41）
    if lower.len() == 1 {
        let c = lower.chars().next().unwrap();
        if c.is_ascii_alphabetic() {
            return Some(0x41 + (c as u16 - b'a' as u16));
        }
        // 数字键 0-9（VK_0 = 0x30）
        if c.is_ascii_digit() {
            return Some(0x30 + (c as u16 - b'0' as u16));
        }
    }
    None
}

/// vk_code 转回可读名（与 parse_trigger_key 保持一一对应）。
///
/// 生产路径不再调用：键盘钩子回调里不允许做格式化 / 落盘（见 keyboard.rs 的
/// 触发键分支）。保留给测试与后续非实时路径的诊断使用。
#[allow(dead_code)]
pub fn vk_to_name(vk: u16) -> String {
    match vk {
        0x14 => "CapsLock".to_string(),
        0x91 => "ScrollLock".to_string(),
        0x13 => "Pause".to_string(),
        0x90 => "NumLock".to_string(),
        0x20 => "Space".to_string(),
        0x0D => "Enter".to_string(),
        0x09 => "Tab".to_string(),
        0x08 => "Backspace".to_string(),
        0x1B => "Esc".to_string(),
        0x2D => "Insert".to_string(),
        0x2E => "Delete".to_string(),
        0x24 => "Home".to_string(),
        0x23 => "End".to_string(),
        0x21 => "PageUp".to_string(),
        0x22 => "PageDown".to_string(),
        0x25 => "Left".to_string(),
        0x26 => "Up".to_string(),
        0x27 => "Right".to_string(),
        0x28 => "Down".to_string(),
        v if (0x70..=0x7B).contains(&v) => format!("F{}", v - 0x6F),
        v if (0x41..=0x5A).contains(&v) => {
            // 字母 A-Z（ASCII 值 'A'..'Z'，可安全收窄到 u8）
            let c = (v as u8 - 0x41 + b'A') as char;
            c.to_uppercase().to_string()
        }
        v if (0x30..=0x39).contains(&v) => {
            // 数字 0-9
            let c = (v as u8 - 0x30 + b'0') as char;
            c.to_string()
        }
        _ => format!("VK_{:02X}", vk),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clear_history, get_history, get_history_enabled, get_history_limit, history_path,
        history_storage_notice, history_write_allowed, is_dangerous_trigger_vk, is_tool_enabled,
        load_history, load_history_checked, load_history_from, parse_trigger_key, push_history,
        remove_history_file, remove_history_item, save_history_to, set_history_enabled,
        set_history_favorite, set_history_limit, set_tool_enabled, should_tick_for_sector,
        vk_to_name, ClipboardHistoryItem, HistoryLoad, HISTORY_DEFAULT_LIMIT, HISTORY_MAX,
    };

    /// 串行化操作全局 HISTORY 的测试，避免并行运行互相污染
    static HISTORY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn parse_trigger_key_supports_lock_and_function_keys() {
        assert_eq!(parse_trigger_key("CapsLock"), Some(0x14));
        assert_eq!(parse_trigger_key("caps"), Some(0x14)); // 别名
        assert_eq!(parse_trigger_key("ScrollLock"), Some(0x91));
        assert_eq!(parse_trigger_key("NumLock"), Some(0x90));
        assert_eq!(parse_trigger_key("Pause"), Some(0x13));
        // F1..F12，新旧格式不区分大小写
        assert_eq!(parse_trigger_key("F1"), Some(0x70));
        assert_eq!(parse_trigger_key("f12"), Some(0x7B));
        assert_eq!(parse_trigger_key("F13"), None); // 超出范围
        assert_eq!(parse_trigger_key("F0"), None);
    }

    #[test]
    fn parse_trigger_key_supports_letters_and_digits() {
        assert_eq!(parse_trigger_key("a"), Some(0x41));
        assert_eq!(parse_trigger_key("Z"), Some(0x5A));
        assert_eq!(parse_trigger_key("m"), Some(0x41 + (b'm' - b'a') as u16));
        assert_eq!(parse_trigger_key("0"), Some(0x30));
        assert_eq!(parse_trigger_key("9"), Some(0x39));
        assert_eq!(parse_trigger_key("5"), Some(0x35));
        // 单字符 F 是字母键 F（VK_F = 0x46），不是功能键
        assert_eq!(parse_trigger_key("f"), Some(0x46));
    }

    #[test]
    fn parse_trigger_key_supports_navigation_and_editing_keys() {
        assert_eq!(parse_trigger_key("Left"), Some(0x25));
        assert_eq!(parse_trigger_key("up"), Some(0x26));
        assert_eq!(parse_trigger_key("Right"), Some(0x27));
        assert_eq!(parse_trigger_key("DOWN"), Some(0x28));
        assert_eq!(parse_trigger_key("Home"), Some(0x24));
        assert_eq!(parse_trigger_key("End"), Some(0x23));
        assert_eq!(parse_trigger_key("PageUp"), Some(0x21));
        assert_eq!(parse_trigger_key("PageDown"), Some(0x22));
        assert_eq!(parse_trigger_key("Insert"), Some(0x2D));
        assert_eq!(parse_trigger_key("Delete"), Some(0x2E));
        assert_eq!(parse_trigger_key("Space"), Some(0x20));
        assert_eq!(parse_trigger_key("Enter"), Some(0x0D));
        assert_eq!(parse_trigger_key("Tab"), Some(0x09));
        assert_eq!(parse_trigger_key("Backspace"), Some(0x08));
        assert_eq!(parse_trigger_key("Esc"), Some(0x1B));
    }

    #[test]
    fn parse_trigger_key_rejects_unknown() {
        assert_eq!(parse_trigger_key(""), None);
        assert_eq!(parse_trigger_key("_"), None);
        assert_eq!(parse_trigger_key("Ctrl"), None); // 纯修饰键不支持作为触发键
        assert_eq!(parse_trigger_key("CapsLock+Shift"), None);
    }

    #[test]
    fn vk_to_name_roundtrips_parse_trigger_key() {
        // vk_to_name 结果再经 parse_trigger_key 应还原同一个 VK
        for vk in [
            0x14, 0x91, 0x90, 0x13, 0x20, 0x0D, 0x09, 0x08, 0x1B, 0x2D, 0x2E, 0x24, 0x23, 0x21,
            0x22, 0x25, 0x26, 0x27, 0x28,
        ] {
            let name = vk_to_name(vk);
            assert_eq!(parse_trigger_key(&name), Some(vk), "name={name}");
        }
        // 字母
        for c in b'A'..=b'Z' {
            let name = vk_to_name(0x41 + (c - b'A') as u16);
            assert_eq!(parse_trigger_key(&name), Some(0x41 + (c - b'A') as u16));
        }
        // 数字
        for c in b'0'..=b'9' {
            let name = vk_to_name(0x30 + (c - b'0') as u16);
            assert_eq!(parse_trigger_key(&name), Some(0x30 + (c - b'0') as u16));
        }
        // F1..F12
        for n in 1..=12u16 {
            let name = vk_to_name(0x70 + n - 1);
            assert_eq!(parse_trigger_key(&name), Some(0x70 + n - 1));
        }
    }

    #[test]
    fn is_dangerous_trigger_vk_flags_input_interfering_keys() {
        // 字母、数字、空格/回车/制表/退格/编辑导航区 均视为会干扰输入的键
        for vk in 0x41..=0x5A {
            assert!(is_dangerous_trigger_vk(vk), "字母 vk=0x{vk:X}");
        }
        for vk in 0x30..=0x39 {
            assert!(is_dangerous_trigger_vk(vk), "数字 vk=0x{vk:X}");
        }
        for vk in [
            0x20, 0x0D, 0x09, 0x08, 0x1B, 0x2D, 0x2E, 0x24, 0x23, 0x21, 0x22, 0x25, 0x26, 0x27,
            0x28,
        ] {
            assert!(is_dangerous_trigger_vk(vk), "编辑/导航 vk=0x{vk:X}");
        }
    }

    #[test]
    fn is_dangerous_trigger_vk_allows_lock_and_function_keys() {
        // 锁定键与功能键可安全作为触发键
        for vk in [0x14, 0x91, 0x90, 0x13] {
            assert!(!is_dangerous_trigger_vk(vk), "锁定键 vk=0x{vk:X}");
        }
        for vk in 0x70..=0x7B {
            assert!(!is_dangerous_trigger_vk(vk), "功能键 vk=0x{vk:X}");
        }
    }

    #[test]
    fn hold_release_snapshot_keeps_keyup_coordinates_until_confirmation() {
        super::reset_hold_release_pending();
        super::mark_hold_release_pending(123, 456);
        assert!(super::is_hold_release_pending());
        assert_eq!(
            super::HOLD_RELEASE_X.load(std::sync::atomic::Ordering::SeqCst),
            123
        );
        assert_eq!(
            super::HOLD_RELEASE_Y.load(std::sync::atomic::Ordering::SeqCst),
            456
        );
        super::reset_hold_release_pending();
        assert!(!super::is_hold_release_pending());
    }

    #[test]
    fn get_history_returns_latest_first() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        push_history("first");
        push_history("second");
        push_history("second"); // 与最近一条相同 → 去重
        let hist = get_history();
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].text, "second", "最新一条应排在最前");
        assert_eq!(hist[1].text, "first");
        let _ = clear_history();
    }

    #[test]
    fn history_deduplicates_only_adjacent_entries() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        push_history("first");
        push_history("second");
        push_history("first");
        push_history("first");

        let hist = get_history();
        assert_eq!(
            hist.iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second", "first"]
        );
        let _ = clear_history();
    }

    #[test]
    fn get_history_ignores_empty_push() {
        // push_history 只忽略真正空串（不 trim：复制的文本保留原样空格）
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        push_history("");
        assert!(get_history().is_empty());
    }

    #[test]
    fn history_enabled_switch_blocks_and_resumes_recording() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        let _ = set_history_limit(HISTORY_DEFAULT_LIMIT);

        let _ = set_history_enabled(false);
        assert!(!get_history_enabled());
        push_history("disabled");
        assert!(get_history().is_empty());

        let _ = set_history_enabled(true);
        assert!(get_history_enabled());
        push_history("enabled");
        assert_eq!(get_history()[0].text, "enabled");
        let _ = clear_history();
    }

    #[test]
    fn get_history_respects_max_cap() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        let _ = set_history_limit(HISTORY_MAX);
        for i in 0..25 {
            push_history(&format!("item-{}", i));
        }
        let hist = get_history();
        assert_eq!(hist.len(), 20, "超出上限后应裁剪为 HISTORY_MAX 条");
        assert_eq!(hist[0].text, "item-24", "最新一条应保留");
        assert_eq!(hist[19].text, "item-5", "最旧一条应被裁剪");
        let _ = clear_history();
        let _ = set_history_limit(HISTORY_DEFAULT_LIMIT);
    }

    #[test]
    fn history_limit_zero_disables_and_trims_to_latest() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        let _ = set_history_limit(3);
        push_history("one");
        push_history("two");
        push_history("three");
        push_history("four");
        let hist = get_history();
        assert_eq!(hist.len(), 3);
        assert_eq!(hist[0].text, "four");
        assert_eq!(hist[2].text, "two");

        let _ = set_history_limit(0);
        assert_eq!(get_history_limit(), 0);
        assert!(get_history().is_empty());
        push_history("ignored");
        assert!(get_history().is_empty());
        let _ = set_history_limit(HISTORY_DEFAULT_LIMIT);
    }

    /// 快速输入工具停用后必须停止收集剪贴板历史。
    ///
    /// 历史属于该工具，只受「记录剪贴板历史」开关控制是不够的：用户关掉整个工具后，
    /// 后台仍会持续把复制的文本加密写入本地，与「已关闭」的认知冲突。
    /// 停用是暂停收集，不是删除：既有历史（含收藏项）保留，重新启用后继续使用。
    #[test]
    fn history_recording_pauses_when_tool_disabled() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 确保断言失败也不会把工具开关留在停用态，污染并行的其它历史测试
        struct ToolEnabledGuard(bool);
        impl Drop for ToolEnabledGuard {
            fn drop(&mut self) {
                set_tool_enabled(self.0);
            }
        }
        let _restore = ToolEnabledGuard(is_tool_enabled());

        let _ = clear_history();
        let _ = set_history_limit(HISTORY_DEFAULT_LIMIT);
        let _ = set_history_enabled(true);

        push_history("before-disable");
        assert_eq!(get_history().len(), 1);

        set_tool_enabled(false);
        assert!(!is_tool_enabled());
        push_history("while-disabled");
        let hist = get_history();
        assert_eq!(hist.len(), 1, "工具停用后不应再追加历史");
        assert_eq!(
            hist[0].text, "before-disable",
            "既有历史应保留，不因停用被删"
        );

        set_tool_enabled(true);
        push_history("after-enable");
        assert_eq!(
            get_history()[0].text,
            "after-enable",
            "重新启用后应恢复收集"
        );

        let _ = clear_history();
    }

    /// 持久化往返：加密写入后能解密读回，内容一致
    #[test]
    fn history_persistence_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("levitaire_test_hist_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let path = tmp.join("clipboard_history.json");

        let items = vec![
            ClipboardHistoryItem {
                preview: "hello".to_string(),
                text: "hello".to_string(),
                favorite: false,
            },
            ClipboardHistoryItem {
                preview: "world".to_string(),
                text: "world".to_string(),
                favorite: false,
            },
        ];
        save_history_to(&path, &items).unwrap();
        let loaded = load_history_from(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].text, "hello");
        assert_eq!(loaded[1].text, "world");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 历史文件不落明文：磁盘内容应为 hex 编码的密文
    #[test]
    fn history_persistence_encrypts_plaintext() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_hist_enc_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let path = tmp.join("clipboard_history.json");

        save_history_to(
            &path,
            &[ClipboardHistoryItem {
                preview: "secret".to_string(),
                text: "secret".to_string(),
                favorite: false,
            }],
        )
        .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.contains("secret"), "历史文件不应包含明文");
        assert!(
            content
                .trim()
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == '\r' || c == '\n'),
            "文件内容应为 hex 密文"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 加载时过滤空文本并裁剪到上限，保留最新条目
    #[test]
    fn history_persistence_filters_and_caps() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = set_history_limit(HISTORY_MAX);
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_hist_cap_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let path = tmp.join("clipboard_history.json");

        let mut items: Vec<ClipboardHistoryItem> = (0..25)
            .map(|i| ClipboardHistoryItem {
                preview: format!("p{}", i),
                text: format!("t{}", i),
                favorite: false,
            })
            .collect();
        items.push(ClipboardHistoryItem {
            preview: String::new(),
            text: String::new(),
            favorite: false,
        });
        save_history_to(&path, &items).unwrap();

        let loaded = load_history_from(&path);
        assert_eq!(loaded.len(), HISTORY_MAX, "空文本应被过滤并裁剪到上限");
        assert_eq!(loaded[0].text, "t5", "最旧一条被裁剪");
        assert_eq!(loaded.last().unwrap().text, "t24", "最新一条应保留");

        let _ = std::fs::remove_dir_all(&tmp);
        let _ = set_history_limit(HISTORY_DEFAULT_LIMIT);
    }

    #[test]
    fn history_persistence_deduplicates_adjacent_entries_only() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = set_history_limit(HISTORY_MAX);
        let tmp = std::env::temp_dir().join(format!(
            "levitaire_test_hist_adjacent_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let path = tmp.join("clipboard_history.json");

        let items = vec![
            ClipboardHistoryItem {
                preview: "a".to_string(),
                text: "a".to_string(),
                favorite: false,
            },
            ClipboardHistoryItem {
                preview: "a duplicate".to_string(),
                text: "a".to_string(),
                favorite: false,
            },
            ClipboardHistoryItem {
                preview: "b".to_string(),
                text: "b".to_string(),
                favorite: false,
            },
            ClipboardHistoryItem {
                preview: "a again".to_string(),
                text: "a".to_string(),
                favorite: false,
            },
        ];
        save_history_to(&path, &items).unwrap();

        let loaded = load_history_from(&path);
        assert_eq!(
            loaded
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "a"]
        );

        let _ = std::fs::remove_dir_all(&tmp);
        let _ = set_history_limit(HISTORY_DEFAULT_LIMIT);
    }

    /// 文件存在但读不出来（占用 / 权限 / IO）时必须报告只读，而不是返回空历史：
    /// 否则下一次保存会把用户的整份剪贴板记录覆盖掉。
    #[test]
    fn unreadable_history_file_is_reported_as_failed() {
        let dir = std::env::temp_dir().join(format!(
            "levitaire_test_hist_unreadable_{}",
            std::process::id()
        ));
        // 用目录占位模拟「文件在、但读取失败」。
        let path = dir.join("clipboard_history.json");
        std::fs::create_dir_all(&path).unwrap();

        match load_history_checked(&path) {
            HistoryLoad::Failed(message) => {
                assert!(
                    message.contains("读取失败"),
                    "错误信息应说明读取失败: {message}"
                );
            }
            _ => panic!("读取失败必须报告，不能当成空历史"),
        }
        assert!(path.is_dir(), "原文件位置不能被改写或删除");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 内容损坏时先旁置备份、再从空历史开始：备份成功才允许后续写入，
    /// 原文件必须完整留在备份里。
    #[test]
    fn corrupt_history_file_is_backed_up_before_starting_empty() {
        let dir = std::env::temp_dir().join(format!(
            "levitaire_test_hist_corrupt_backup_{}",
            std::process::id()
        ));
        // 同名目录可能残留自上一次失败的运行，先清干净再断言备份数量。
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clipboard_history.json");
        std::fs::write(&path, "not valid content").unwrap();

        assert!(
            matches!(load_history_checked(&path), HistoryLoad::Corrupt(ref message) if message.contains("已备份")),
            "损坏备份后必须给用户一条可展示的提示"
        );
        assert!(!path.exists(), "损坏的原文件应已移走");
        let backups: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".bak-"))
            .collect();
        assert_eq!(backups.len(), 1, "必须留下一份可恢复的备份");
        assert_eq!(
            std::fs::read_to_string(backups[0].path()).unwrap(),
            "not valid content"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 删除失败（例如路径被占用）必须如实返回错误，让 clear_history 保持只读。
    #[test]
    fn remove_history_file_reports_failure_and_keeps_the_path() {
        let dir =
            std::env::temp_dir().join(format!("levitaire_test_hist_remove_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clipboard_history.json");
        // 目录占位：remove_file 必定失败。
        std::fs::create_dir_all(&path).unwrap();

        assert!(remove_history_file(&path).is_err(), "删除目录必须报告失败");
        assert!(path.is_dir(), "失败时不能动原路径");

        let _ = std::fs::remove_dir_all(&path);
        assert!(remove_history_file(&path).is_ok(), "文件本就不存在视为已删除");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 启动时读取失败 → 写回闸门关闭；显式清空后才重新允许写入。
    #[test]
    fn unreadable_history_file_blocks_persistence_until_cleared() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = history_path();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&path);
        // 目录占位模拟「文件在、但读取失败」。
        std::fs::create_dir_all(&path).unwrap();

        let _ = set_history_enabled(true);
        load_history();
        assert!(history_storage_notice().is_some(), "必须暴露只读原因");
        assert!(!history_write_allowed(), "只读期间禁止写回");

        let _ = std::fs::remove_dir_all(&path);
        let _ = clear_history();
        assert!(history_storage_notice().is_none());
        assert!(history_write_allowed(), "清空后应恢复可写");
    }

    /// 损坏文件已备份后只提示、不封锁写入：不能因为一次解析失败就让用户
    /// 本场会话的新剪贴板记录全部丢失。
    #[test]
    fn corrupt_history_file_keeps_writes_allowed() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = history_path();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::write(&path, "not valid content").unwrap();

        let _ = set_history_enabled(true);
        load_history();
        let notice = history_storage_notice().expect("损坏备份后必须提示用户");
        assert!(notice.contains("已备份"), "提示应说明已备份: {notice}");
        assert!(history_write_allowed(), "损坏已备份后应允许继续写入");

        let _ = clear_history();
        assert!(history_storage_notice().is_none());
    }

    /// 损坏文件 / 非法内容 / 文件缺失均应被安全忽略（返回空），不 panic
    #[test]
    fn history_persistence_tolerates_corrupt_file() {
        let tmp = std::env::temp_dir().join(format!(
            "levitaire_test_hist_corrupt_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);

        let corrupt = tmp.join("clipboard_history.json");
        std::fs::write(&corrupt, "not valid content").unwrap();
        assert!(load_history_from(&corrupt).is_empty());

        // hex 有效但 DPAPI 解密失败（伪造密文）也应返回空
        let fake = tmp.join("fake.json");
        std::fs::write(&fake, "0011aaff").unwrap();
        assert!(load_history_from(&fake).is_empty());

        // 文件缺失
        let missing = tmp.join("missing.json");
        assert!(load_history_from(&missing).is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// load_history 应从持久化文件恢复内存历史（模拟启动时恢复），并覆盖现有内存内容
    #[test]
    fn load_history_restores_persisted_items() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        let path = history_path();
        let _ = std::fs::remove_file(&path);

        // 持久化一条记录（cfg(test) 下 history_path 指向临时目录）
        save_history_to(
            &path,
            &[ClipboardHistoryItem {
                preview: "persisted".to_string(),
                text: "persisted".to_string(),
                favorite: false,
            }],
        )
        .unwrap();

        // 先在内存放入一条不同的内容，验证 load 会用文件内容覆盖
        push_history("in-memory");
        assert_eq!(get_history()[0].text, "in-memory");

        load_history();
        let hist = get_history();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].text, "persisted", "load 应恢复文件中的历史");

        let _ = clear_history();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn favorite_pins_item_to_front_and_survives_trim() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        let _ = set_history_limit(3);
        push_history("one");
        push_history("two");
        push_history("three");

        // 收藏最旧的 one：它应固定到列表最前
        assert!(set_history_favorite("one", true));
        let hist = get_history();
        assert_eq!(hist[0].text, "one");
        assert!(hist[0].favorite);

        // 继续复制新内容，滚动窗口应裁掉「最旧的非收藏项」，收藏项不被挤出
        push_history("four");
        push_history("five");
        push_history("six");
        let hist = get_history();
        let texts: Vec<&str> = hist.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, vec!["one", "six", "five", "four"]);

        // 取消收藏后，one 重新按时间顺序回到最近记录中（此处超出 3 条限制被裁掉）
        assert!(set_history_favorite("one", false));
        let history = get_history();
        let texts: Vec<&str> = history.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, vec!["six", "five", "four"]);

        let _ = clear_history();
        let _ = set_history_limit(HISTORY_DEFAULT_LIMIT);
    }

    #[test]
    fn favorite_is_idempotent_and_marks_all_duplicates() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        push_history("first");
        push_history("second");
        push_history("first"); // 非相邻重复项
        assert!(set_history_favorite("first", true));
        let favs: Vec<bool> = get_history()
            .iter()
            .filter(|item| item.text == "first")
            .map(|item| item.favorite)
            .collect();
        assert_eq!(favs, vec![true, true], "同文本记录应一并收藏");

        // 已经是收藏态时再次收藏不产生变更
        assert!(!set_history_favorite("first", true));
        let _ = clear_history();
    }

    #[test]
    fn remove_history_item_deletes_specific_text() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        push_history("one");
        push_history("two");
        push_history("three");

        assert!(remove_history_item("two").unwrap());
        let history = get_history();
        let texts: Vec<&str> = history.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, vec!["three", "one"]);

        assert!(!remove_history_item("missing").unwrap());
        let _ = clear_history();
    }

    #[test]
    fn remove_history_item_removes_favorited_and_duplicate_occurrences() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        push_history("secret");
        push_history("other");
        push_history("secret"); // 非相邻重复项
        set_history_favorite("secret", true);

        assert!(remove_history_item("secret").unwrap());
        let history = get_history();
        let texts: Vec<&str> = history.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, vec!["other"], "删除应清除全部同文本记录");

        let _ = clear_history();
    }

    #[test]
    fn removing_last_item_leaves_empty_history() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = clear_history();
        push_history("only");
        assert!(remove_history_item("only").unwrap());
        assert!(get_history().is_empty());
        let _ = clear_history();
    }

    /// 收藏状态应随持久化文件往返保留，旧版文件缺失 favorite 字段时按 false 读取
    #[test]
    fn favorite_persists_through_roundtrip_and_old_file_loads_as_false() {
        let _guard = HISTORY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = set_history_limit(HISTORY_MAX);
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_hist_fav_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let path = tmp.join("clipboard_history.json");

        let items = vec![
            ClipboardHistoryItem {
                preview: "pinned".to_string(),
                text: "pinned".to_string(),
                favorite: true,
            },
            ClipboardHistoryItem {
                preview: "recent".to_string(),
                text: "recent".to_string(),
                favorite: false,
            },
        ];
        save_history_to(&path, &items).unwrap();
        let loaded = load_history_from(&path);
        assert_eq!(loaded.len(), 2);
        assert!(loaded[0].favorite);
        assert!(!loaded[1].favorite);

        // 旧版 JSON 序列（无 favorite 字段）读取时默认 false，不 panic
        let old_json = serde_json::json!([
            { "preview": "old", "text": "old" },
            { "preview": "pinned-old", "text": "pinned-old", "favorite": true }
        ]);
        let old_plaintext = serde_json::to_vec(&old_json).unwrap();
        let encrypted = crate::utils::crypto::encrypt(&old_plaintext).unwrap();
        std::fs::write(&path, crate::utils::crypto::to_hex(&encrypted)).unwrap();
        let loaded = load_history_from(&path);
        assert_eq!(loaded.len(), 2);
        assert!(!loaded[0].favorite, "缺失字段应默认非收藏");
        assert!(loaded[1].favorite);

        let _ = std::fs::remove_dir_all(&tmp);
        let _ = set_history_limit(HISTORY_DEFAULT_LIMIT);
    }

    /// 源码级哨兵：`begin_wheel_inner` 每次唤起都要按「光标所在显示器」重算并下发窗口物理尺寸。
    ///
    /// 转盘窗口是**隐藏着**被搬到光标所在显示器的，Windows 不给隐藏窗口补 WM_DPICHANGED，
    /// 所以必须每次主动下发。若退回 `win.scale_factor()`（隐藏搬屏后它仍是旧屏的值）或删掉
    /// `set_size`，在非 100% 缩放的屏幕上窗口物理尺寸与 WebView2 的 DPR 就会错位：
    /// CSS 视口被压小、320px 的转盘溢出窗口，被裁成「正方形」。
    #[test]
    fn begin_wheel_rescales_window_to_cursor_monitor() {
        let src = include_str!("quick_input.rs");
        // 只取该函数体：断言字符串本身也写在本文文件里，全文件 contains 会自己命中自己（假绿）。
        let start = src
            .find("fn begin_wheel_inner")
            .expect("begin_wheel_inner 被改名/移动，请同步本守卫");
        let end = src[start..]
            .find("\npub fn begin_wheel(")
            .expect("未找到 begin_wheel_inner 的结束边界，请同步本守卫");
        let body = &src[start..start + end];

        assert!(
            body.contains("scale_at_point(pos.x, pos.y)"),
            "begin_wheel_inner 必须用 scale_at_point 按光标所在显示器取缩放比，\
             不能用 win.scale_factor()（隐藏搬屏后它还是旧屏的值）"
        );
        assert!(
            body.contains("set_size(tauri::PhysicalSize::new("),
            "begin_wheel_inner 必须按显示器缩放比下发窗口物理尺寸，\
             否则 WebView2 的 DPR 变了而窗口尺寸没变，转盘会溢出被裁成正方形"
        );
    }

    // ─── 音效：刻度音的播放判据 ────────────────────────────────

    /// 换到另一个真实扇区才响。
    #[test]
    fn tick_fires_only_when_moving_between_real_sectors() {
        assert!(should_tick_for_sector(0, 1), "0 → 1 是换扇区，应响");
        assert!(should_tick_for_sector(1, 0), "1 → 0 是换扇区，应响");
        assert!(should_tick_for_sector(-2, 0), "会话首个扇区应响");
        assert!(!should_tick_for_sector(3, 3), "同一扇区不应重复响");
        assert!(!should_tick_for_sector(-1, -1), "死区里持续上报 -1 不应响");
    }

    /// 回归：鼠标划进 / 划出中心死区（-1）不应产生刻度音。
    ///
    /// 死区不是「某个扇区」—— 用户把鼠标移到圆心是为了看中心放大的完整标签。
    /// 若判据只写 `previous != index`，则「扇区 → 死区」与「死区 → 扇区」都会被
    /// 当成换扇区：来回穿过圆心就会听到一串多余的"咔咔"。
    #[test]
    fn tick_is_silent_around_the_dead_zone() {
        // 扇区 2 → 死区：不响
        assert!(
            !should_tick_for_sector(2, -1),
            "划入中心死区不该响：死区不是扇区"
        );
        // 死区 → 扇区 2：这确实是从「无选中」变成「选中了 2」，应响一次
        assert!(
            should_tick_for_sector(-1, 2),
            "从死区划回扇区应响一次，否则用户感觉不到选中了什么"
        );
        // 连续在死区里上报（前端 16ms 一次的坐标可能一直落在死区内）：一次都不响
        for _ in 0..5 {
            assert!(!should_tick_for_sector(-1, -1), "死区内重复上报不该响");
        }
    }

    /// 契约：`play_sound` 是钩子线程安全的 —— 只能做原子读 + 起线程。
    ///
    /// `end_wheel_inner` 会从 keyboard hook 的 keyup 分支进来。若 `play_sound` 里
    /// 出现同步播放（合成 WAV + WinRT 初始化是毫秒级），会超出 LowLevelHooksTimeout，
    /// 使系统**静默卸载整个键盘钩子**（症状：触发键突然全失效）。
    /// 源码级钉住：函数体里不得出现 `play_inner` / `synth_wav` 这类同步路径。
    ///
    /// ⚠️ 取函数体前必须先**归一化行尾**。本文件是 CRLF，而按 `\n` 拼的边界串
    /// 在 `\r\n` 里只是「碰巧」能匹配 —— 一旦工作区行尾被切换（本项目行尾不统一，
    /// 见 RUNTIME.md），守卫会静默失效而不是报错。归一化后与行尾无关。
    #[test]
    fn play_sound_stays_hook_thread_safe() {
        let src = include_str!("quick_input.rs").replace("\r\n", "\n");
        let start = src
            .find("pub fn play_sound(")
            .expect("play_sound 被改名/移动，请同步本守卫");
        let end = src[start..]
            .find("\n/// 扇区高亮变化时播放刻度音")
            .expect("未找到 play_sound 的结束边界，请同步本守卫");
        let body = &src[start..start + end];
        // 先剥注释：把同步调用注释掉在文本层面仍会命中，那样守卫形同虚设。
        let code: String = body
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in ["play_inner", "synth_wav", "CoInitializeEx", "thread::sleep"] {
            assert!(
                !code.contains(forbidden),
                "play_sound 里出现了 `{forbidden}` —— 这会让它在钩子线程上阻塞，\
                 超出 LowLevelHooksTimeout 后系统会静默卸载整个键盘钩子。\
                 音效必须只走 `play_cue`（内部 thread::spawn 后立即返回）"
            );
        }
        assert!(
            code.contains("play_cue("),
            "play_sound 应通过 play_cue 起线程播放，而不是自己同步播"
        );
    }

    /// 覆盖守卫：**每个会话边界函数**都要复位刻度哨兵。
    ///
    /// 哨兵（`SOUND_LAST_TICK_SECTOR = -2`）的唯一作用是让「新会话的第一个扇区必定响」。
    /// 漏掉一处复位，就会拿上一次会话的末位扇区做比较 —— 若鼠标恰好停在同一索引的扇区上，
    /// `should_tick_for_sector(prev, cur)` 判为「同扇区」⇒ **首个刻度音静默丢失**，
    /// 症状是「有时唤出转盘后第一下没声音」，极难复现也极难归因。
    ///
    /// 这里按「函数」而不是「全文件计数」对齐：文件里 `CURRENT_HIGHLIGHT.store(-1)`
    /// 有多处，但其中 begin_wheel_inner 内的失败回滚、toggle_wheel 自愈等
    /// 要么在复位点之前、要么紧跟着重新进 begin_wheel_inner，本就不需要各自再复位。
    /// 真正需要成对的是这 5 个「会话 / 换级边界」——换级（expand / back）会换掉
    /// 整个扇区集合，语义上等同新会话，漏复位会让换级后的首个刻度音静默丢失。
    #[test]
    fn every_session_boundary_resets_the_tick_sentinel() {
        let src = include_str!("quick_input.rs").replace("\r\n", "\n");
        for (func, boundary) in [
            ("fn begin_wheel_inner", "\npub fn begin_wheel("),
            ("fn end_wheel_inner", "\npub fn end_wheel("),
            ("pub fn confirm_hold_wheel", "\npub fn back_wheel("),
            ("pub fn back_wheel(", "\npub fn confirm_by_click("),
            ("pub fn confirm_by_click", "\npub fn toggle_wheel("),
        ] {
            let start = src
                .find(func)
                .unwrap_or_else(|| panic!("{func} 被改名/移动，请同步本守卫"));
            let rest = &src[start..];
            let end = rest
                .find(boundary)
                .unwrap_or_else(|| panic!("{func} 的结束边界没找到，请同步本守卫"));
            let body = rest[..end]
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                body.contains("SOUND_LAST_TICK_SECTOR.store(-2"),
                "{func} 没有复位刻度哨兵 —— 新会话的首个刻度音会与上一次会话的\
                 末位扇区比较，鼠标停在同一扇区时首声静默丢失"
            );
        }
    }
}
