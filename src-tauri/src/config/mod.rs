use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::*;

/// AI 服务配置
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AiConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    /// API 类型："anthropic" 或 "openai"（兼容 OpenAI API 格式的第三方服务）
    #[serde(default = "default_api_type")]
    pub api_type: String,
    /// 单次响应的输出上限（token）。0 表示自动：按输入长度估算并夹在合理区间内，
    /// OpenAI 兼容服务在自动模式下交给服务端按模型上限决定。
    #[serde(default)]
    pub max_tokens: u32,
}

fn default_api_type() -> String {
    "anthropic".to_string()
}

/// Appearance preferences shared by every webview window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemePreferences {
    pub theme: String,
    pub accent: String,
    pub scheme: String,
}

fn default_theme() -> String {
    "light".to_string()
}

fn default_theme_accent() -> String {
    "blue".to_string()
}

fn default_theme_scheme() -> String {
    "cloud".to_string()
}

fn default_orb_icon() -> String {
    "jellyfish".to_string()
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            base_url: String::from("https://api.anthropic.com"),
            model: String::from("claude-sonnet-5"),
            api_type: default_api_type(),
            max_tokens: 0,
        }
    }
}

/// 悬浮窗位置（物理像素坐标），用于位置记忆
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowPosition {
    pub x: i32,
    pub y: i32,
}

/// 应用全局配置（与 config.json 文件结构对应）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub ai: AiConfig,
    /// Stored outside webview localStorage so newly opened tool windows share the same appearance.
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_theme_accent")]
    pub theme_accent: String,
    #[serde(default = "default_theme_scheme")]
    pub theme_scheme: String,
    #[serde(default = "default_orb_icon")]
    pub orb_icon: String,
    /// DPAPI 加密后的 API Key（十六进制编码），与 ai.api_key 互斥存储
    /// 加载时自动解密填入 ai.api_key；保存时自动加密填入此字段，清空 ai.api_key
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_encrypted: Option<String>,
    /// 仅内存标记（不落盘）：本次启动解密 api_key_encrypted 失败。
    /// 为 true 时保存配置必须保留原加密字段，否则换用户、漫游配置异常、
    /// 备份还原等临时性解密失败会在启动写盘时把用户 Key 永久抹掉。
    #[serde(skip)]
    pub api_key_decrypt_failed: bool,
    /// 截图全局快捷键，如 "Ctrl+Shift+A"；空串表示不启用
    #[serde(default)]
    pub screenshot_hotkey: String,
    /// 屏幕草稿全局快捷键，空字符串表示关闭
    #[serde(default = "default_sketch_hotkey")]
    pub sketch_hotkey: String,
    #[serde(default = "default_sketch_enabled")]
    pub sketch_enabled: bool,
    /// 截图工具是否启用（仅启用时热键才触发）。默认 true（与 registry defaultEnabled 一致）
    #[serde(default = "default_screenshot_enabled")]
    pub screenshot_enabled: bool,
    /// 文字工具栏是否启用（关闭后选中文本不再弹出工具栏）。默认 true（与 registry defaultEnabled 一致）
    #[serde(default = "default_text_toolbar_enabled")]
    pub text_toolbar_enabled: bool,
    /// 悬浮工具栏启用的功能 ID 列表（如 ["copy","search",...]）。空表示使用默认全量
    #[serde(default)]
    pub toolbar_features: Vec<String>,
    /// 工具栏功能按钮顺序 ID 列表（全量有序，如 ["copy","search",...]）。空表示使用默认顺序。
    /// 与 toolbar_features（启用子集）相互独立：禁用功能不删除其排序位置
    #[serde(default)]
    pub toolbar_feature_order: Vec<String>,
    /// 文字工具栏「搜索」使用的搜索引擎 ID（如 "bing"/"google"/"baidu"）。空串表示使用默认 Bing
    #[serde(default)]
    pub search_engine: String,
    /// 去重粒度配置（JSON 字符串，前端解析）。空串表示使用默认值
    #[serde(default)]
    pub dedup_mode: String,
    /// MD5 加密输出位数："32" 或 "16"。空串表示使用默认值 32
    #[serde(default)]
    pub md5_length: String,
    /// 文本编号样式（JSON 字符串，前端解析）：number-dot / letter-dot / paren / cn-ordinal。空串表示使用默认值
    #[serde(default)]
    pub numbering_style: String,
    /// 清除功能启用的清除项 ID 列表（如 ["clear-spaces","clear-newlines",...]）。
    /// 空列表表示使用默认全量（与 toolbar_features 一致）
    #[serde(default)]
    pub clear_options: Vec<String>,
    /// TTS 朗读配置（JSON 字符串，前端解析）：{rate,voiceId,volume}。空串表示使用默认值
    #[serde(default)]
    pub tts_config: String,
    /// 系统监控工具是否启用（仅启用时 palette 卡片可激活）。默认 false
    #[serde(default = "default_system_monitor_enabled")]
    pub system_monitor_enabled: bool,
    /// 系统清理工具是否启用（仅启用时 palette 卡片可激活）。默认 false
    #[serde(default = "default_system_cleaner_enabled")]
    pub system_cleaner_enabled: bool,
    /// 隔离区保留期（天）。0 = 不自动清理（由用户显式彻底删除）。
    /// 用户数据条目例外：即使为 0 也必须先隔离（§10.1）。默认 7
    #[serde(default = "default_system_cleaner_quarantine_days")]
    pub system_cleaner_quarantine_days: u32,
    /// 看门狗设置（JSON 字符串，前端解析）：见 `disk_cleanup::watchdog::WatchSettings`。
    /// 空串表示使用默认值（默认**关闭**）
    #[serde(default)]
    pub system_cleaner_watch: String,
    /// 系统监控采集间隔（毫秒），默认 1000。运行时可改，无需重启采集线程
    #[serde(default = "default_system_monitor_interval_ms")]
    pub system_monitor_interval_ms: u64,
    /// 系统监控配置（JSON 字符串，前端解析）：如 {"intervalMs":1000}。空串表示使用默认值
    #[serde(default)]
    pub system_monitor_config: String,
    /// 番茄钟配置（JSON 字符串，前端解析）：如 {"workMinutes":25,"roundsBeforeLongBreak":4}。
    /// 空串表示使用默认值。番茄钟已并入时间工具（time-overlay），随 timer_enabled 启停。
    #[serde(default)]
    pub pomodoro_config: String,
    /// 通用时钟与计时工具是否启用
    #[serde(default)]
    pub timer_enabled: bool,
    #[serde(default = "default_timer_reminders_enabled")]
    pub timer_reminders_enabled: bool,
    #[serde(default = "default_timer_reminder_sound")]
    pub timer_reminder_sound: String,
    #[serde(default = "default_timer_lunar_enabled")]
    pub timer_lunar_enabled: bool,
    /// 待办清单工具是否启用。默认关闭，避免新增常驻窗口打扰现有用户。
    #[serde(default)]
    pub todo_enabled: bool,
    /// 待办提醒是否启用。默认开启。
    #[serde(default = "default_todo_reminders_enabled")]
    pub todo_reminders_enabled: bool,
    /// 待办提醒声音：tone / none。
    #[serde(default = "default_todo_reminder_sound")]
    pub todo_reminder_sound: String,
    /// Global shortcut that opens the todo window and focuses the new-task field.
    #[serde(default = "default_todo_quick_add_hotkey")]
    pub todo_quick_add_hotkey: String,
    /// 录屏工具是否启用（仅启用时热键才触发）。默认 false
    #[serde(default)]
    pub recording_enabled: bool,
    /// 录屏全局快捷键，如 "Ctrl+Shift+G"；空串表示不启用
    #[serde(default)]
    pub recording_hotkey: String,
    /// 录屏配置（JSON 字符串，前端解析）：如 {"fps":10,"maxDurationSec":30,"quality":"medium"}。
    /// 空串表示使用默认值
    #[serde(default)]
    pub recording_config: String,
    /// 录屏文件保存路径（目录）。空串表示未设置，每次保存时弹出对话框选择位置
    #[serde(default)]
    pub recording_save_path: String,
    /// 截图文件保存路径（目录）。空串表示未设置，每次保存时弹出对话框选择位置
    #[serde(default)]
    pub screenshot_save_path: String,
    /// 贴图窗口边框颜色（#RRGGBB）
    #[serde(default = "default_pin_border_color")]
    pub pin_border_color: String,
    /// 贴图窗口边框粗细（像素），范围 1-8
    #[serde(default = "default_pin_border_width")]
    pub pin_border_width: u32,
    /// 自启动工具 ID 列表（应用启动时自动打开窗口的工具，如 ["system-monitor"]）
    #[serde(default)]
    pub tools_autostart: Vec<String>,
    /// 悬浮窗位置记忆（窗口 id → 物理坐标），如 "orb"、"monitor-overlay"、"time-overlay"。
    /// 空 map 表示尚未记忆任何位置，各窗口回退到默认定位
    #[serde(default)]
    pub window_positions: HashMap<String, WindowPosition>,
    /// 快速输入转盘工具是否启用（仅启用时触发键才唤起转盘）。默认 false
    #[serde(default = "default_quick_input_enabled")]
    pub quick_input_enabled: bool,
    /// 快速输入转盘触发键名（如 "CapsLock"、"F8"）。空串表示默认 CapsLock
    #[serde(default = "default_quick_input_trigger_key")]
    pub quick_input_trigger_key: String,
    /// 快速输入转盘触发模式："click" = 单击切换（再点击触发键关闭，鼠标点击扇区选中）；
    /// "hold" = 按住唤起（松开触发键即按当前高亮扇区选中）。默认 click
    #[serde(default = "default_quick_input_mode")]
    pub quick_input_mode: String,
    /// 快速输入剪贴板历史保留条数，0 表示不记录历史，默认 5 条。
    #[serde(default = "default_quick_input_history_limit")]
    pub quick_input_history_limit: usize,
    /// Whether quick-input clipboard history is recorded and available. Defaults to true.
    #[serde(default = "default_quick_input_history_enabled")]
    pub quick_input_history_enabled: bool,
    /// 快速输入转盘预设提示词（JSON 字符串，前端解析）：[{"label":"","text":""}]。空串表示无预设
    #[serde(default)]
    pub quick_input_snippets: String,
    /// 快速输入转盘预设提示词是否启用（关闭后转盘不再展示预设词，已保存内容保留）。默认 true
    #[serde(default = "default_quick_input_snippets_enabled")]
    pub quick_input_snippets_enabled: bool,
    /// 快速输入转盘的音效反馈是否启用（唤出 / 切扇区 / 确认 / 取消）。
    /// 默认 false：转盘是高频操作，新增的声音不该在用户没同意前就出现在耳朵里。
    #[serde(default = "default_quick_input_sound_enabled")]
    pub quick_input_sound_enabled: bool,
    /// 快速输入转盘音效风格："minimal" = 极简（只保留唤出与确认）、
    /// "standard" = 标准（含切扇区刻度音）、"none" = 静音。默认 standard。
    #[serde(default = "default_quick_input_sound_style")]
    pub quick_input_sound_style: String,
    /// 快速输入转盘音效音量，0-100（整数百分比）。默认 45。
    #[serde(default = "default_quick_input_sound_volume")]
    pub quick_input_sound_volume: u32,
    /// 便利贴工具是否启用（仅启用时 palette 卡片可激活）。默认 false，避免新增常驻窗口打扰现有用户。
    #[serde(default)]
    pub sticky_notes_enabled: bool,
    /// 通用工具是否启用。默认 true（与 registry 的 defaultEnabled 一致）。
    /// 该工具没有热键，启用态只用于「面板勾选」与「禁用时收起悬浮窗」——
    /// 缺了它，palette 的「全部关闭」就只改前端勾选、关不掉已打开的通用工具窗口。
    #[serde(default = "default_utility_hub_enabled")]
    pub utility_hub_enabled: bool,
    /// 文件暂存架是否启用。默认 false，避免升级后凭空多出一扇常驻窗口。
    #[serde(default)]
    pub file_shelf_enabled: bool,
}

fn default_quick_input_enabled() -> bool {
    false
}

fn default_todo_reminders_enabled() -> bool {
    true
}

fn default_timer_reminders_enabled() -> bool {
    true
}
fn default_timer_reminder_sound() -> String {
    "tone".to_string()
}
fn default_timer_lunar_enabled() -> bool {
    true
}
fn default_todo_reminder_sound() -> String {
    "tone".to_string()
}
fn default_todo_quick_add_hotkey() -> String {
    "Ctrl+Alt+T".to_string()
}

fn default_quick_input_trigger_key() -> String {
    "CapsLock".to_string()
}

fn default_quick_input_mode() -> String {
    "click".to_string()
}

fn default_quick_input_history_limit() -> usize {
    5
}

fn default_quick_input_history_enabled() -> bool {
    true
}

fn default_quick_input_snippets_enabled() -> bool {
    true
}

/// 快速输入音效默认关闭：转盘会被高频唤起，声音必须由用户主动打开。
fn default_quick_input_sound_enabled() -> bool {
    false
}

fn default_quick_input_sound_style() -> String {
    SOUND_STYLE_STANDARD.to_string()
}

fn default_quick_input_sound_volume() -> u32 {
    45
}

/// 音效风格取值。音量上限统一为 100（百分比）。
///
/// 只有 `minimal` 与 `standard` 会出现在设置页的下拉框里。`none` 是**归一化兜底**，
/// 不对外暴露：静音的正确表达是「关掉音效反馈开关」，否则会出现「开关是开的但我听不到」
/// 这种自相矛盾的状态。保留它是因为对陈旧 / 手改过的配置文件不能直接当作非法值回退成
/// standard —— 那会让一个本想静音的用户突然开始听到声音。
pub const SOUND_STYLE_MINIMAL: &str = "minimal";
pub const SOUND_STYLE_STANDARD: &str = "standard";
pub const SOUND_STYLE_NONE: &str = "none";
pub const SOUND_VOLUME_MAX: u32 = 100;

/// 校验并归一化音效风格：非法值回退标准风格，避免持久化了脏值后转盘一声不响。
pub fn normalize_sound_style(style: &str) -> &'static str {
    match style.trim().to_lowercase().as_str() {
        SOUND_STYLE_MINIMAL => SOUND_STYLE_MINIMAL,
        SOUND_STYLE_NONE => SOUND_STYLE_NONE,
        _ => SOUND_STYLE_STANDARD,
    }
}

fn default_screenshot_enabled() -> bool {
    true
}

fn default_sketch_hotkey() -> String {
    "Ctrl+Shift+D".to_string()
}

fn default_sketch_enabled() -> bool {
    true
}

fn default_utility_hub_enabled() -> bool {
    true
}

fn default_text_toolbar_enabled() -> bool {
    true
}

fn default_system_monitor_enabled() -> bool {
    false
}

fn default_system_cleaner_enabled() -> bool {
    false
}

fn default_system_cleaner_quarantine_days() -> u32 {
    // 与隔离区常量共用同一个值，避免两处各写一个 7 后漂移。
    crate::disk_cleanup::quarantine::DEFAULT_RETENTION_DAYS
}

fn default_system_monitor_interval_ms() -> u64 {
    1000
}

pub const DEFAULT_PIN_BORDER_COLOR: &str = "#00C8FF";

fn default_pin_border_color() -> String {
    DEFAULT_PIN_BORDER_COLOR.to_string()
}

fn default_pin_border_width() -> u32 {
    1
}

pub const PIN_BORDER_MIN_WIDTH: u32 = 1;
pub const PIN_BORDER_MAX_WIDTH: u32 = 8;

fn normalize_pin_border_color(value: &str) -> Option<String> {
    let value = value.trim();
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("#{}", hex.to_ascii_uppercase()))
}

fn normalize_pin_border_width(value: u32) -> u32 {
    value.clamp(PIN_BORDER_MIN_WIDTH, PIN_BORDER_MAX_WIDTH)
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            ai: AiConfig::default(),
            theme: default_theme(),
            theme_accent: default_theme_accent(),
            theme_scheme: default_theme_scheme(),
            orb_icon: default_orb_icon(),
            api_key_encrypted: None,
            api_key_decrypt_failed: false,
            screenshot_hotkey: String::new(),
            sketch_hotkey: default_sketch_hotkey(),
            sketch_enabled: default_sketch_enabled(),
            screenshot_enabled: default_screenshot_enabled(),
            text_toolbar_enabled: default_text_toolbar_enabled(),
            toolbar_features: Vec::new(),
            toolbar_feature_order: Vec::new(),
            search_engine: String::new(),
            dedup_mode: String::new(),
            md5_length: String::new(),
            numbering_style: String::new(),
            clear_options: Vec::new(),
            tts_config: String::new(),
            system_monitor_enabled: default_system_monitor_enabled(),
            system_cleaner_enabled: default_system_cleaner_enabled(),
            system_cleaner_quarantine_days: default_system_cleaner_quarantine_days(),
            system_cleaner_watch: String::new(),
            system_monitor_interval_ms: default_system_monitor_interval_ms(),
            system_monitor_config: String::new(),
            pomodoro_config: String::new(),
            timer_enabled: false,
            timer_reminders_enabled: default_timer_reminders_enabled(),
            timer_reminder_sound: default_timer_reminder_sound(),
            timer_lunar_enabled: default_timer_lunar_enabled(),
            todo_enabled: false,
            todo_reminders_enabled: default_todo_reminders_enabled(),
            todo_reminder_sound: default_todo_reminder_sound(),
            todo_quick_add_hotkey: default_todo_quick_add_hotkey(),
            recording_enabled: false,
            recording_hotkey: String::new(),
            recording_config: String::new(),
            recording_save_path: String::new(),
            screenshot_save_path: String::new(),
            pin_border_color: default_pin_border_color(),
            pin_border_width: default_pin_border_width(),
            tools_autostart: Vec::new(),
            window_positions: HashMap::new(),
            quick_input_enabled: default_quick_input_enabled(),
            quick_input_trigger_key: default_quick_input_trigger_key(),
            quick_input_mode: default_quick_input_mode(),
            quick_input_history_limit: default_quick_input_history_limit(),
            quick_input_history_enabled: default_quick_input_history_enabled(),
            quick_input_snippets: String::new(),
            quick_input_snippets_enabled: default_quick_input_snippets_enabled(),
            quick_input_sound_enabled: default_quick_input_sound_enabled(),
            quick_input_sound_style: default_quick_input_sound_style(),
            quick_input_sound_volume: default_quick_input_sound_volume(),
            sticky_notes_enabled: false,
            utility_hub_enabled: default_utility_hub_enabled(),
            file_shelf_enabled: false,
        }
    }
}

/// 启动时一次性读取的配置快照（减少加锁次数）
pub struct StartupConfig {
    pub ai_config: AiConfig,
    pub screenshot_hotkey: String,
    pub sketch_hotkey: String,
    pub sketch_enabled: bool,
    pub screenshot_enabled: bool,
    pub todo_enabled: bool,
    pub todo_quick_add_hotkey: String,
    pub text_toolbar_enabled: bool,
    pub recording_hotkey: String,
    pub recording_enabled: bool,
    pub quick_input_enabled: bool,
    pub quick_input_trigger_key: String,
}

/// 配置管理器（线程安全）
pub struct ConfigManager {
    config: Mutex<AppConfig>,
    config_path: PathBuf,
    /// 启动时配置文件加载发现的问题。`readonly` 为 true 时拒绝任何写回；
    /// 「内容损坏、已备份」这类提示不阻止写入。
    load_error: Option<crate::utils::storage::LoadIssue>,
}

// Settings commands may arrive concurrently from independent webviews. Serialize
// disk writes so their temporary-file replacements cannot race each other.
static CONFIG_SAVE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn config_save_lock() -> &'static Mutex<()> {
    CONFIG_SAVE_LOCK.get_or_init(|| Mutex::new(()))
}

impl Default for ConfigManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ConfigManager {
    /// 创建配置管理器，从文件加载配置，若文件不存在则使用默认值并写入
    pub fn new() -> Self {
        Self::from_path(Self::get_config_path())
    }

    /// 从指定路径加载；测试也走这里，确保只读状态确实传进管理器。
    fn from_path(config_path: PathBuf) -> Self {
        let (config, load_error) = Self::load_config_with_notice(&config_path);
        let manager = Self {
            config: Mutex::new(config),
            config_path,
            load_error,
        };
        // 确保配置文件存在。只读时不得写回：原文件可能完好，
        // 用默认值覆盖会让热键、工具开关、API Key 等设置一次性丢失。
        if !manager.is_readonly() {
            if let Err(error) = manager.save_config() {
                // 首次启动/文件不存在时写盘失败（磁盘只读、路径不可写）不应静默：
                // 用户会以为设置保存成功，重启后却发现全部回到默认值。
                crate::utils::logger::log("config", &format!("初始化配置文件写入失败: {}", error));
            }
        }
        manager
    }

    /// 启动时配置文件加载发现的问题（供前端提示）；`None` 表示正常。
    pub fn load_notice(&self) -> Option<String> {
        self.load_error.as_ref().map(|issue| issue.message.clone())
    }

    /// 本次运行是否因配置读取失败而只读。
    ///
    /// 只读时内存里是**默认配置**，不代表用户的真实设置。调用方不得拿它做
    /// 破坏性决策（例如按默认保留期永久删除隔离区内容）。
    pub fn is_readonly(&self) -> bool {
        self.load_error
            .as_ref()
            .is_some_and(|issue| issue.is_readonly())
    }

    /// 内存里的配置是否**可信**（就是用户文件里的内容）。
    ///
    /// 读取失败（只读）与内容损坏（已备份、本次从默认值开始）都为 `false`：
    /// 两者都会让内存里变成默认配置，用户原本的保留期等设置已经丢了。调用方
    /// 不得拿这份默认值做不可逆决策（如按默认 7 天永久删除隔离区内容）。
    /// 配置文件本来就不存在（首次使用）时为 `true` —— 默认值就是应有的值。
    pub fn is_reliable(&self) -> bool {
        self.load_error.is_none()
    }

    /// 只读模式下拒绝任何写操作，并把原因交给调用方展示给用户。
    fn ensure_writable(&self) -> Result<(), String> {
        match &self.load_error {
            Some(issue) if issue.is_readonly() => Err(issue.message.clone()),
            _ => Ok(()),
        }
    }

    /// 一次性获取启动时需要的所有配置（减少加锁次数）
    pub fn get_startup_config(&self) -> Result<StartupConfig, String> {
        let c = self
            .config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))?;
        Ok(StartupConfig {
            ai_config: c.ai.clone(),
            screenshot_hotkey: c.screenshot_hotkey.clone(),
            sketch_hotkey: c.sketch_hotkey.clone(),
            sketch_enabled: c.sketch_enabled,
            screenshot_enabled: c.screenshot_enabled,
            todo_enabled: c.todo_enabled,
            todo_quick_add_hotkey: c.todo_quick_add_hotkey.clone(),
            text_toolbar_enabled: c.text_toolbar_enabled,
            recording_hotkey: c.recording_hotkey.clone(),
            recording_enabled: c.recording_enabled,
            quick_input_enabled: c.quick_input_enabled,
            quick_input_trigger_key: c.quick_input_trigger_key.clone(),
        })
    }

    /// 获取配置文件路径
    fn get_config_path() -> PathBuf {
        let data_dir = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
        let app_dir = data_dir.join("levitaire");
        // 确保目录存在
        let _ = fs::create_dir_all(&app_dir);
        app_dir.join("config.json")
    }

    /// 从文件加载配置（仅测试使用：只关心配置值，不关心只读状态）
    /// 支持旧格式（明文 api_key）自动迁移为加密存储
    #[cfg(test)]
    fn load_config(path: &Path) -> AppConfig {
        Self::load_config_with_notice(path).0
    }

    /// 读取配置文件，返回配置与「读取失败、禁止写回」的原因。
    ///
    /// - 文件不存在：首次使用，默认配置且可正常写入；
    /// - 内容损坏（非 UTF-8 或 JSON 解析失败）：把原文件旁置备份后从默认值开始；
    /// - 读取失败（占用 / 权限 / IO 错误）：原文件可能完好，返回原因并进入只读，
    ///   后续任何保存都会被 [`Self::save_config`] 拒绝。
    fn load_config_with_notice(
        path: &Path,
    ) -> (AppConfig, Option<crate::utils::storage::LoadIssue>) {
        let content = match crate::utils::storage::read_file(path, "配置文件") {
            crate::utils::storage::ReadFile::Missing => {
                crate::utils::logger::log("config", "配置文件不存在，使用默认配置");
                return (AppConfig::default(), None);
            }
            crate::utils::storage::ReadFile::Failed { message } => {
                return (
                    AppConfig::default(),
                    Some(crate::utils::storage::LoadIssue::readonly(message)),
                );
            }
            crate::utils::storage::ReadFile::Corrupt => {
                return Self::corrupt_fallback(path, "配置文件不是合法 UTF-8");
            }
            crate::utils::storage::ReadFile::Read(content) => content,
        };

        let mut config = match serde_json::from_str::<AppConfig>(&content) {
            Ok(config) => config,
            Err(e) => {
                return Self::corrupt_fallback(path, &format!("配置文件解析失败: {}", e));
            }
        };

        // 优先从加密字段解密 API Key
        if let Some(ref encrypted_hex) = config.api_key_encrypted {
            match crate::utils::crypto::from_hex(encrypted_hex)
                .and_then(|bytes| crate::utils::crypto::decrypt(&bytes))
                .and_then(|decrypted| {
                    String::from_utf8(decrypted).map_err(|e| format!("UTF-8 解码失败: {}", e))
                }) {
                Ok(api_key) => {
                    config.ai.api_key = api_key;
                    config.api_key_decrypt_failed = false;
                    crate::utils::logger::log("config", "已从加密字段解密 API Key");
                }
                Err(e) => {
                    // 解密失败可能只是环境暂时不匹配（换用户、漫游、
                    // 备份还原），保留密文字段等待下次启动重试
                    config.api_key_decrypt_failed = true;
                    crate::utils::logger::log(
                        "config",
                        &format!("解密 API Key 失败: {}, 保留原加密字段", e),
                    );
                }
            }
        }
        // 兼容旧格式：api_key 明文存储，首次保存后会自动升级为加密格式
        crate::utils::logger::log("config", "配置文件加载成功");
        (config, None)
    }

    /// 内容损坏时先把原文件旁置备份，再从默认配置开始。
    /// 备份失败时原文件仍占着原路径，必须改为只读并返回原因。
    fn corrupt_fallback(
        path: &Path,
        detail: &str,
    ) -> (AppConfig, Option<crate::utils::storage::LoadIssue>) {
        match crate::utils::storage::backup_corrupt_file(path, "配置文件") {
            Ok(backup) => {
                crate::utils::logger::log(
                    "config",
                    &format!("{detail}，已备份为 {}，使用默认配置", backup.display()),
                );
                let backup_name = backup
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| backup.display().to_string());
                (
                    AppConfig::default(),
                    Some(crate::utils::storage::LoadIssue::info(format!(
                        "配置文件内容损坏，已备份为 {backup_name}，本次已恢复默认设置；请重新检查快捷键、工具开关等设置"
                    ))),
                )
            }
            Err(message) => (
                AppConfig::default(),
                Some(crate::utils::storage::LoadIssue::readonly(message)),
            ),
        }
    }

    /// 保存配置到文件（在锁内克隆数据，释放锁后再做序列化和 IO，避免持锁阻塞）
    /// 自动将 api_key 明文加密后存储，内存中保留明文供运行时使用
    fn save_config(&self) -> Result<(), String> {
        // 启动时没读出来的配置不允许写回：内存里是默认值，写回就等于
        // 用默认设置覆盖用户原有文件。
        self.ensure_writable()?;
        let _save_guard = config_save_lock()
            .lock()
            .map_err(|e| format!("获取配置保存锁失败: {}", e))?;
        let mut config_to_save = self
            .config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))?
            .clone();
        let wrote_new_key = self.write_config_to_disk(&mut config_to_save)?;
        if wrote_new_key {
            // 新密文已落盘，内存中的「启动时解密失败」标记必须一起复位：
            // 它只对旧密文成立，否则用户随后清空 Key 时会被误判成
            // 「解密失败、不能清」，旧 Key 重启后又会被恢复。
            if let Ok(mut config) = self.config.lock() {
                config.api_key_decrypt_failed = false;
            }
        }
        crate::utils::logger::log("config", "配置文件保存成功");
        Ok(())
    }

    /// 在持有配置保存锁的前提下，加密 API Key 并把配置原子写入磁盘。
    /// 返回本次是否写入了新的密文（用于成功落盘后复位解密失败标记）。
    fn write_config_to_disk(&self, config_to_save: &mut AppConfig) -> Result<bool, String> {
        // 本次是否写入了新的密文（用户填了非空 Key）。落盘成功后要同步复位
        // 内存里的解密失败标记，否则同一次会话里后续的清空操作会被误判。
        let mut wrote_new_key = false;
        if config_to_save.ai.api_key.is_empty() {
            // 用户清空了 API Key：同时清除加密字段，防止重启后旧 Key 恢复。
            // 但本次启动解密失败时内存里本就没有明文，不能据此判定用户要清空，
            // 否则一次临时性失败就会永久丢失 Key。
            if !config_to_save.api_key_decrypt_failed {
                config_to_save.api_key_encrypted = None;
            }
        } else {
            // 将 api_key 加密存储到 api_key_encrypted 字段
            let encrypted = crate::utils::crypto::encrypt(config_to_save.ai.api_key.as_bytes())
                .map_err(|e| {
                    crate::utils::logger::log("config", &format!("API Key 加密失败: {}", e));
                    format!("API Key 加密失败，配置未保存: {}", e)
                })?;
            config_to_save.api_key_encrypted = Some(crate::utils::crypto::to_hex(&encrypted));
            // 已写入新密文，解密失败标记随之失效
            config_to_save.api_key_decrypt_failed = false;
            wrote_new_key = true;
            crate::utils::logger::log("config", "API Key 已加密存储");
            // 加密成功后清空明文 api_key（文件中不保存明文）
            config_to_save.ai.api_key = String::new();
        }

        let content = serde_json::to_string_pretty(&config_to_save)
            .map_err(|e| format!("序列化配置失败: {}", e))?;
        let temp_path = self
            .config_path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        // 先写临时文件并落盘（sync_all），再原子 rename。只 write + rename 的话，
        // 断电/强杀时 NTFS 可能只保住了 rename 元数据，留下 0 字节或半截配置，
        // 下次启动就会被当作损坏文件备份、用户设置全丢。
        let mut temp_file =
            fs::File::create(&temp_path).map_err(|e| format!("写入临时配置文件失败: {}", e))?;
        temp_file
            .write_all(content.as_bytes())
            .map_err(|e| format!("写入临时配置文件失败: {}", e))?;
        temp_file
            .sync_all()
            .map_err(|e| format!("同步临时配置文件失败: {}", e))?;
        drop(temp_file);
        if let Err(e) = fs::rename(&temp_path, &self.config_path) {
            let _ = fs::remove_file(&temp_path);
            return Err(format!("替换配置文件失败: {}", e));
        }
        Ok(wrote_new_key)
    }

    /// 获取 AI 配置的快照
    pub fn get_ai_config(&self) -> Result<AiConfig, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.ai.clone())
    }

    /// 更新 AI 配置：在同一把保存锁内完成「准备候选配置 → 落盘 → 提交内存」，
    /// 落盘失败时内存不变。成功时返回被替换的旧配置。
    pub fn update_ai_config(&self, new_ai_config: AiConfig) -> Result<AiConfig, String> {
        self.ensure_writable()?;
        let _save_guard = config_save_lock()
            .lock()
            .map_err(|e| format!("获取配置保存锁失败: {}", e))?;
        let mut candidate = self
            .config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))?
            .clone();
        let previous = candidate.ai.clone();
        candidate.ai = new_ai_config.clone();
        let wrote_new_key = self.write_config_to_disk(&mut candidate)?;
        let mut config = self
            .config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))?;
        config.ai = new_ai_config;
        if wrote_new_key {
            config.api_key_decrypt_failed = false;
        }
        drop(config);
        crate::utils::logger::log("config", "配置文件保存成功");
        Ok(previous)
    }

    /// 条件回滚 AI 配置：仅当当前配置仍是 `expected` 时才写回 `previous`，
    /// 避免覆盖并发期间更新的配置。返回是否实际执行了回滚。
    pub fn restore_ai_config_if_unchanged(
        &self,
        expected: &AiConfig,
        previous: AiConfig,
    ) -> Result<bool, String> {
        self.ensure_writable()?;
        let _save_guard = config_save_lock()
            .lock()
            .map_err(|e| format!("获取配置保存锁失败: {}", e))?;
        let mut candidate = self
            .config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))?
            .clone();
        if candidate.ai != *expected {
            return Ok(false);
        }
        candidate.ai = previous.clone();
        let wrote_new_key = self.write_config_to_disk(&mut candidate)?;
        let mut config = self
            .config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))?;
        config.ai = previous;
        if wrote_new_key {
            config.api_key_decrypt_failed = false;
        }
        Ok(true)
    }

    pub fn get_theme_preferences(&self) -> Result<ThemePreferences, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| ThemePreferences {
                theme: c.theme.clone(),
                accent: c.theme_accent.clone(),
                scheme: c.theme_scheme.clone(),
            })
    }

    pub fn update_orb_icon(&self, icon: String) -> Result<(), String> {
        const VALID: &[&str] = &[
            "jellyfish",
            "ufo",
            "butterfly",
            "balloon",
            "rocket",
            "cloud",
            "plane",
            "dandelion",
            "kite",
            "bubble",
        ];
        if !VALID.contains(&icon.as_str()) {
            return Err("不支持的悬浮球形象".to_string());
        }
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|mut c| {
                c.orb_icon = icon;
            })?;
        self.save_config()
    }

    pub fn update_theme_preferences(&self, preferences: ThemePreferences) -> Result<(), String> {
        if !matches!(preferences.theme.as_str(), "light" | "dark" | "system") {
            return Err("主题必须是 light、dark 或 system".to_string());
        }
        if !matches!(
            preferences.accent.as_str(),
            "blue" | "cyan" | "teal" | "green" | "indigo" | "violet"
        ) {
            return Err("不支持的主题色".to_string());
        }
        if !matches!(
            preferences.scheme.as_str(),
            "signal"
                | "cloud"
                | "studio"
                | "quartz"
                | "moss"
                | "ember"
                | "arctic"
                | "mono"
                | "iris"
                | "dusk"
        ) {
            return Err("不支持的界面风格".to_string());
        }
        let requested = preferences.clone();
        let previous = {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            let previous = ThemePreferences {
                theme: config.theme.clone(),
                accent: config.theme_accent.clone(),
                scheme: config.theme_scheme.clone(),
            };
            config.theme = preferences.theme;
            config.theme_accent = preferences.accent;
            config.theme_scheme = preferences.scheme;
            previous
        };
        if let Err(error) = self.save_config() {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            // Do not overwrite a newer preference update that raced this failed write.
            if config.theme == requested.theme
                && config.theme_accent == requested.accent
                && config.theme_scheme == requested.scheme
            {
                config.theme = previous.theme;
                config.theme_accent = previous.accent;
                config.theme_scheme = previous.scheme;
            }
            return Err(error);
        }
        Ok(())
    }

    /// 获取截图快捷键（空串表示未设置）
    pub fn get_screenshot_hotkey(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.screenshot_hotkey.clone())
    }

    /// 更新截图快捷键并持久化
    pub fn update_screenshot_hotkey(&self, hotkey: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.screenshot_hotkey = hotkey;
        }
        self.save_config()
    }

    pub fn get_sketch_hotkey(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.sketch_hotkey.clone())
    }

    pub fn update_sketch_hotkey(&self, hotkey: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.sketch_hotkey = hotkey;
        }
        self.save_config()
    }

    pub fn get_sketch_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.sketch_enabled)
    }

    pub fn update_sketch_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.sketch_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取截图工具启用状态
    pub fn get_screenshot_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.screenshot_enabled)
    }

    /// 更新截图工具启用状态并持久化
    pub fn update_screenshot_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.screenshot_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取文字工具栏启用状态
    pub fn get_text_toolbar_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.text_toolbar_enabled)
    }

    /// 更新文字工具栏启用状态并持久化
    pub fn update_text_toolbar_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.text_toolbar_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取工具栏启用的功能 ID 列表
    pub fn get_toolbar_features(&self) -> Result<Vec<String>, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.toolbar_features.clone())
    }

    /// 更新工具栏启用的功能 ID 列表并持久化
    pub fn update_toolbar_features(&self, features: Vec<String>) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.toolbar_features = features;
        }
        self.save_config()
    }

    /// 获取工具栏功能按钮顺序 ID 列表
    pub fn get_toolbar_feature_order(&self) -> Result<Vec<String>, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.toolbar_feature_order.clone())
    }

    /// 更新工具栏功能按钮顺序 ID 列表并持久化
    pub fn update_toolbar_feature_order(&self, order: Vec<String>) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.toolbar_feature_order = order;
        }
        self.save_config()
    }

    /// 获取搜索引擎配置（空串表示未设置，前端取默认 Bing）
    pub fn get_search_engine(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.search_engine.clone())
    }

    /// 更新搜索引擎配置并持久化
    pub fn update_search_engine(&self, engine: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.search_engine = engine;
        }
        self.save_config()
    }

    /// 获取去重粒度配置（JSON 字符串，空串表示未设置）
    pub fn get_dedup_mode(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.dedup_mode.clone())
    }

    /// 更新去重粒度配置并持久化
    pub fn update_dedup_mode(&self, mode: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.dedup_mode = mode;
        }
        self.save_config()
    }

    /// 获取 MD5 位数配置（空串表示未设置，前端取默认 32）
    pub fn get_md5_length(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.md5_length.clone())
    }

    /// 更新 MD5 位数配置并持久化
    pub fn update_md5_length(&self, length: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.md5_length = length;
        }
        self.save_config()
    }

    /// 获取编号样式配置（空串表示未设置，前端取默认值）
    pub fn get_numbering_style(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.numbering_style.clone())
    }

    /// 更新编号样式配置并持久化
    pub fn update_numbering_style(&self, style: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.numbering_style = style;
        }
        self.save_config()
    }

    /// 获取清除功能启用的清除项 ID 列表（空列表表示未设置，前端取默认全量）
    pub fn get_clear_options(&self) -> Result<Vec<String>, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.clear_options.clone())
    }

    /// 更新清除功能启用的清除项 ID 列表并持久化
    pub fn update_clear_options(&self, options: Vec<String>) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.clear_options = options;
        }
        self.save_config()
    }

    /// 获取 TTS 朗读配置（JSON 字符串，空串表示未设置，前端取默认值）
    pub fn get_tts_config(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.tts_config.clone())
    }

    /// 更新 TTS 朗读配置并持久化
    pub fn update_tts_config(&self, tts_config: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.tts_config = tts_config;
        }
        self.save_config()
    }

    /// 获取系统监控工具启用状态
    pub fn get_system_monitor_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.system_monitor_enabled)
    }

    /// 获取系统清理工具启用状态
    pub fn get_system_cleaner_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.system_cleaner_enabled)
    }

    /// 更新系统清理工具启用状态并持久化
    pub fn update_system_cleaner_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.system_cleaner_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取看门狗设置。空串或解析失败一律回退到默认（**默认关闭**）——
    /// 一个读不出来的设置绝不该让看门狗开始每天扫盘。
    pub fn get_system_cleaner_watch(
        &self,
    ) -> Result<crate::disk_cleanup::watchdog::WatchSettings, String> {
        let raw = self
            .config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))?
            .system_cleaner_watch
            .clone();
        if raw.trim().is_empty() {
            return Ok(crate::disk_cleanup::watchdog::WatchSettings::default());
        }
        Ok(serde_json::from_str(&raw)
            .map(|settings: crate::disk_cleanup::watchdog::WatchSettings| settings.normalized())
            .unwrap_or_default())
    }

    /// 保存看门狗设置。
    ///
    /// `input` **没有监视目录字段**（`deny_unknown_fields`）—— 目录只能由后端通过
    /// 目录对话框加入，前端提供路径这条通路根本不存在（I1）。
    pub fn update_system_cleaner_watch(
        &self,
        input: &crate::disk_cleanup::watchdog::WatchSettingsInput,
    ) -> Result<crate::disk_cleanup::watchdog::WatchSettings, String> {
        let merged = self.get_system_cleaner_watch()?.apply(input);
        let text =
            serde_json::to_string(&merged).map_err(|e| format!("序列化看门狗设置失败: {e}"))?;
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.system_cleaner_watch = text;
        }
        self.save_config()?;
        Ok(merged)
    }

    /// 直接写入一份完整的看门狗设置（**只给后端自己调用**：加/删监视目录用）。
    pub fn store_system_cleaner_watch(
        &self,
        settings: &crate::disk_cleanup::watchdog::WatchSettings,
    ) -> Result<(), String> {
        let text =
            serde_json::to_string(settings).map_err(|e| format!("序列化看门狗设置失败: {e}"))?;
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.system_cleaner_watch = text;
        }
        self.save_config()
    }

    /// 获取隔离区保留期（天）
    pub fn get_system_cleaner_quarantine_days(&self) -> Result<u32, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.system_cleaner_quarantine_days)
    }

    /// 更新隔离区保留期。只接受 `0 | 7 | 14 | 30`：**拒绝任意值**，
    /// 免得写出一个 3 天之类没人预期的保留期，而隔离区的语义就是"给足反悔时间"。
    pub fn update_system_cleaner_quarantine_days(&self, days: u32) -> Result<(), String> {
        if !crate::disk_cleanup::quarantine::RETENTION_CHOICES.contains(&days) {
            return Err(format!(
                "保留期只能是 {:?} 之一，收到 {days}",
                crate::disk_cleanup::quarantine::RETENTION_CHOICES
            ));
        }
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.system_cleaner_quarantine_days = days;
        }
        self.save_config()
    }

    /// 更新系统监控工具启用状态并持久化
    pub fn update_system_monitor_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.system_monitor_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取系统监控采集间隔（毫秒）
    pub fn get_system_monitor_interval_ms(&self) -> Result<u64, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.system_monitor_interval_ms)
    }

    /// 更新系统监控采集间隔并持久化
    pub fn update_system_monitor_interval_ms(&self, ms: u64) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.system_monitor_interval_ms = ms;
        }
        self.save_config()
    }

    /// 获取系统监控配置（JSON 字符串，空串表示未设置，前端取默认值）
    pub fn get_system_monitor_config(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.system_monitor_config.clone())
    }

    /// 更新系统监控配置并持久化
    pub fn update_system_monitor_config(&self, config: String) -> Result<(), String> {
        {
            let mut config_lock = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config_lock.system_monitor_config = config;
        }
        self.save_config()
    }

    pub fn get_timer_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.timer_enabled)
    }

    pub fn update_timer_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.timer_enabled = enabled;
        }
        self.save_config()
    }

    pub fn get_timer_reminders_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.timer_reminders_enabled)
    }

    pub fn update_timer_reminders_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.timer_reminders_enabled = enabled;
        }
        self.save_config()
    }

    pub fn get_timer_reminder_sound(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.timer_reminder_sound.clone())
    }

    pub fn update_timer_reminder_sound(&self, sound: String) -> Result<(), String> {
        let sound = if sound == "none" {
            "none".to_string()
        } else {
            "tone".to_string()
        };
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.timer_reminder_sound = sound;
        }
        self.save_config()
    }

    pub fn get_timer_lunar_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.timer_lunar_enabled)
    }

    pub fn update_timer_lunar_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.timer_lunar_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取番茄钟配置（JSON 字符串，空串表示未设置，前端取默认值）
    pub fn get_pomodoro_config(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.pomodoro_config.clone())
    }

    /// 更新番茄钟配置并持久化
    pub fn update_pomodoro_config(&self, config: String) -> Result<(), String> {
        {
            let mut config_lock = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config_lock.pomodoro_config = config;
        }
        self.save_config()
    }

    /// 获取待办清单工具启用状态
    pub fn get_todo_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.todo_enabled)
    }

    /// 更新待办清单工具启用状态并持久化
    pub fn update_todo_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.todo_enabled = enabled;
        }
        self.save_config()
    }

    pub fn get_todo_quick_add_hotkey(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("Failed to lock config: {e}"))
            .map(|config| config.todo_quick_add_hotkey.clone())
    }

    pub fn update_todo_quick_add_hotkey(&self, hotkey: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("Failed to lock config: {e}"))?;
            config.todo_quick_add_hotkey = hotkey;
        }
        self.save_config()
    }

    pub fn get_todo_reminders_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.todo_reminders_enabled)
    }

    pub fn update_todo_reminders_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            self.config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?
                .todo_reminders_enabled = enabled;
        }
        self.save_config()
    }

    pub fn get_todo_reminder_sound(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.todo_reminder_sound.clone())
    }

    pub fn update_todo_reminder_sound(&self, sound: String) -> Result<(), String> {
        let sound = if sound == "none" {
            "none".to_string()
        } else {
            "tone".to_string()
        };
        {
            self.config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?
                .todo_reminder_sound = sound;
        }
        self.save_config()
    }

    /// 获取录屏工具启用状态
    pub fn get_recording_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.recording_enabled)
    }

    /// 更新录屏工具启用状态并持久化
    pub fn update_recording_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.recording_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取录屏快捷键（空串表示未设置）
    pub fn get_recording_hotkey(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.recording_hotkey.clone())
    }

    /// 更新录屏快捷键并持久化
    pub fn update_recording_hotkey(&self, hotkey: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.recording_hotkey = hotkey;
        }
        self.save_config()
    }

    /// 获取录屏配置（JSON 字符串，空串表示未设置，前端取默认值）
    pub fn get_recording_config(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.recording_config.clone())
    }

    /// 更新录屏配置并持久化
    pub fn update_recording_config(&self, config: String) -> Result<(), String> {
        {
            let mut config_lock = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config_lock.recording_config = config;
        }
        self.save_config()
    }

    /// 获取录屏文件保存路径（空串表示未设置，每次保存时弹出对话框）
    pub fn get_recording_save_path(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.recording_save_path.clone())
    }

    /// 更新录屏文件保存路径并持久化
    pub fn update_recording_save_path(&self, path: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.recording_save_path = path;
        }
        self.save_config()
    }

    /// 获取截图文件保存路径（空串表示未设置，每次保存时弹出对话框）
    pub fn get_screenshot_save_path(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.screenshot_save_path.clone())
    }

    /// 更新截图文件保存路径并持久化
    pub fn update_screenshot_save_path(&self, path: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.screenshot_save_path = path;
        }
        self.save_config()
    }

    /// 获取贴图窗口边框颜色。
    pub fn get_pin_border_color(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| {
                normalize_pin_border_color(&c.pin_border_color)
                    .unwrap_or_else(default_pin_border_color)
            })
    }

    /// 更新贴图窗口边框颜色并持久化。
    pub fn update_pin_border_color(&self, color: String) -> Result<(), String> {
        let normalized = normalize_pin_border_color(&color)
            .ok_or_else(|| "贴图边框颜色无效，应为 #RRGGBB".to_string())?;
        let previous;
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            previous = config.pin_border_color.clone();
            config.pin_border_color = normalized.clone();
        }
        if let Err(error) = self.save_config() {
            if let Ok(mut config) = self.config.lock() {
                // Do not undo a newer update that arrived while this save was running.
                if config.pin_border_color == normalized {
                    config.pin_border_color = previous;
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// 获取贴图窗口边框粗细（像素）。
    pub fn get_pin_border_width(&self) -> Result<u32, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| normalize_pin_border_width(c.pin_border_width))
    }

    /// 更新贴图窗口边框粗细并持久化。
    pub fn update_pin_border_width(&self, width: u32) -> Result<(), String> {
        if !(PIN_BORDER_MIN_WIDTH..=PIN_BORDER_MAX_WIDTH).contains(&width) {
            return Err(format!(
                "贴图边框粗细应为 {}-{} 像素",
                PIN_BORDER_MIN_WIDTH, PIN_BORDER_MAX_WIDTH
            ));
        }
        let previous;
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            previous = config.pin_border_width;
            config.pin_border_width = width;
        }
        if let Err(error) = self.save_config() {
            if let Ok(mut config) = self.config.lock() {
                // Do not undo a newer update that arrived while this save was running.
                if config.pin_border_width == width {
                    config.pin_border_width = previous;
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// 获取自启动工具 ID 列表
    pub fn get_tools_autostart(&self) -> Result<Vec<String>, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.tools_autostart.clone())
    }

    /// 更新自启动工具 ID 列表并持久化
    pub fn update_tools_autostart(&self, ids: Vec<String>) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.tools_autostart = ids;
        }
        self.save_config()
    }

    /// 获取指定悬浮窗的记忆位置（None 表示尚未记忆）
    pub fn get_window_position(&self, window_id: &str) -> Result<Option<WindowPosition>, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.window_positions.get(window_id).copied())
    }

    /// 记忆指定悬浮窗位置并持久化
    pub fn set_window_position(&self, window_id: &str, pos: WindowPosition) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.window_positions.insert(window_id.to_string(), pos);
        }
        self.save_config()
    }

    /// 清除指定悬浮窗的记忆位置并持久化，使其回退到默认定位
    pub fn reset_window_position(&self, window_id: &str) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.window_positions.remove(window_id);
        }
        self.save_config()
    }

    /// 获取快速输入转盘工具启用状态
    pub fn get_quick_input_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.quick_input_enabled)
    }

    /// 更新快速输入转盘工具启用状态并持久化
    pub fn update_quick_input_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取快速输入转盘触发键名（空串表示默认 CapsLock）
    pub fn get_quick_input_trigger_key(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.quick_input_trigger_key.clone())
    }

    /// 更新快速输入转盘触发键名并持久化
    pub fn update_quick_input_trigger_key(&self, key: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_trigger_key = key;
        }
        self.save_config()
    }

    /// 获取快速输入转盘触发模式（"click" = 单击切换，"hold" = 按住唤起）
    pub fn get_quick_input_mode(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.quick_input_mode.clone())
    }

    /// 更新快速输入转盘触发模式并持久化
    pub fn update_quick_input_mode(&self, mode: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_mode = mode;
        }
        self.save_config()
    }

    /// 获取快速输入剪贴板历史保留条数。
    pub fn get_quick_input_history_limit(&self) -> Result<usize, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.quick_input_history_limit)
    }

    /// 更新快速输入剪贴板历史保留条数并持久化。
    pub fn update_quick_input_history_limit(&self, limit: usize) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_history_limit = limit;
        }
        self.save_config()
    }

    pub fn get_quick_input_history_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.quick_input_history_enabled)
    }

    pub fn update_quick_input_history_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_history_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取快速输入转盘预设提示词（JSON 字符串，空串表示无预设）
    pub fn get_quick_input_snippets(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.quick_input_snippets.clone())
    }

    /// 更新快速输入转盘预设提示词并持久化
    pub fn update_quick_input_snippets(&self, snippets: String) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_snippets = snippets;
        }
        self.save_config()
    }

    /// 获取快速输入转盘预设提示词是否启用
    pub fn get_quick_input_snippets_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.quick_input_snippets_enabled)
    }

    /// 更新快速输入转盘预设提示词启用状态并持久化
    pub fn update_quick_input_snippets_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_snippets_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取快速输入转盘音效开关
    pub fn get_quick_input_sound_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.quick_input_sound_enabled)
    }

    /// 更新快速输入转盘音效开关并持久化。
    pub fn update_quick_input_sound_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_sound_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取快速输入转盘音效风格（已归一化，非法值回退 standard）
    pub fn get_quick_input_sound_style(&self) -> Result<String, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| normalize_sound_style(&c.quick_input_sound_style).to_string())
    }

    /// 更新快速输入转盘音效风格并持久化（写入前归一化）
    pub fn update_quick_input_sound_style(&self, style: String) -> Result<(), String> {
        let normalized = normalize_sound_style(&style).to_string();
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_sound_style = normalized;
        }
        self.save_config()
    }

    /// 获取快速输入转盘音效音量（0-100，越界会被夹取）
    pub fn get_quick_input_sound_volume(&self) -> Result<u32, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.quick_input_sound_volume.min(SOUND_VOLUME_MAX))
    }

    /// 更新快速输入转盘音效音量并持久化（越界夹取到 0-100）
    pub fn update_quick_input_sound_volume(&self, volume: u32) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.quick_input_sound_volume = volume.min(SOUND_VOLUME_MAX);
        }
        self.save_config()
    }

    /// 获取便利贴工具启用状态
    pub fn get_sticky_notes_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.sticky_notes_enabled)
    }

    /// 更新便利贴工具启用状态并持久化
    pub fn update_sticky_notes_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.sticky_notes_enabled = enabled;
        }
        self.save_config()
    }

    /// 获取通用工具启用状态
    pub fn get_utility_hub_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.utility_hub_enabled)
    }

    pub fn get_file_shelf_enabled(&self) -> Result<bool, String> {
        self.config
            .lock()
            .map_err(|e| format!("获取配置锁失败: {}", e))
            .map(|c| c.file_shelf_enabled)
    }

    pub fn update_file_shelf_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.file_shelf_enabled = enabled;
        }
        self.save_config()
    }

    /// 更新通用工具启用状态并持久化
    pub fn update_utility_hub_enabled(&self, enabled: bool) -> Result<(), String> {
        {
            let mut config = self
                .config
                .lock()
                .map_err(|e| format!("获取配置锁失败: {}", e))?;
            config.utility_hub_enabled = enabled;
        }
        self.save_config()
    }
}

// ─── 开机自启动（Windows 注册表） ────────────────────────────────

const REG_RUN_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const REG_VALUE_NAME_STR: &str = "LevitaireService";

/// 获取当前可执行文件路径（UTF-16）
fn get_exe_path_wide() -> Result<Vec<u16>, String> {
    let mut buf = [0u16; 520];
    let len = unsafe { windows::Win32::System::LibraryLoader::GetModuleFileNameW(None, &mut buf) };
    if len == 0 {
        return Err("获取可执行文件路径失败".to_string());
    }
    // 返回值等于缓冲容量说明路径被截断，直接报错避免写入不完整路径
    if len as usize >= buf.len() {
        return Err("可执行文件路径过长，可能被截断".to_string());
    }
    Ok(buf[..len as usize].to_vec())
}

/// 将字符串转为 PCWSTR（含 null 终止符）
fn to_pcwstr(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 给 exe 路径两端加双引号（UTF-16），避免路径含空格时注册表 Run 键无法启动
fn quote_exe_path_wide(exe_path: &[u16]) -> Vec<u16> {
    let mut quoted = Vec::with_capacity(exe_path.len() + 2);
    quoted.push(b'"' as u16);
    quoted.extend_from_slice(exe_path);
    quoted.push(b'"' as u16);
    quoted
}

/// 构建注册表 Run 键的 REG_SZ 数据（UTF-16，末尾含 NUL 终止符）
///
/// REG_SZ 必须以 NUL 结尾：缺少终止符时部分系统组件与安全软件会把数据当成
/// 不完整路径，导致重启后不会自动启动。
fn build_auto_start_value(exe_path: &[u16]) -> Vec<u16> {
    let mut data = quote_exe_path_wide(exe_path);
    data.push(0);
    data
}

/// 开机自启动状态
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AutoStartStatus {
    /// 自启动项存在且指向当前程序（不校验系统的「启动应用」禁用位）
    pub enabled: bool,
    /// 自启动项存在但指向其他路径（程序被移动/旧版本残留），实际不会生效
    pub stale: bool,
}

/// 从注册表 Run 值中解析出可执行文件路径
///
/// 返回值第二项表示整条内容是否被双引号包裹：
/// - `"C:\path\app.exe" --arg`：引号只包路径，解析结果可直接比较；
/// - `"C:\path\app.exe --arg"`：引号包住整条命令行，Windows 会把引号内
///   整串当成可执行文件名，实际无法启动，必须判为失效；
/// - 未加引号：保留完整文本，由调用方按“路径 + 参数”兜底匹配。
fn parse_auto_start_path(raw: &[u16]) -> (String, bool) {
    let text = String::from_utf16_lossy(raw);
    let text = text.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    if let Some(rest) = text.strip_prefix('"') {
        return match rest.find('"') {
            Some(end) => (rest[..end].to_string(), true),
            // 引号未闭合：Windows 会把引号后的整段剩余内容当成一个文件名，
            // 因此保留剩余内容做精确比较（若后面还跟参数，自然匹配不上）
            None => (rest.to_string(), true),
        };
    }
    (text.to_string(), false)
}

/// 展开路径中的 `%VAR%` 环境变量（Windows 变量名不区分大小写）
///
/// 程序自己写入的始终是绝对路径；这里兼容旧安装器或第三方工具写入的
/// `%LOCALAPPDATA%\...` 形式。未定义的变量保持原样，与系统
/// `ExpandEnvironmentStrings` 的行为一致。
fn expand_auto_start_env(value: &str) -> String {
    let mut expanded = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('%') {
        expanded.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        match after_start.find('%') {
            Some(end) if end > 0 => {
                let name = &after_start[..end];
                match std::env::var(name) {
                    Ok(var) => expanded.push_str(&var),
                    Err(_) => {
                        expanded.push('%');
                        expanded.push_str(name);
                        expanded.push('%');
                    }
                }
                rest = &after_start[end + 1..];
            }
            // 空变量名（"%%"）：系统输出一个 '%' 并从第二个 % 继续扫描
            Some(_) => {
                expanded.push('%');
                rest = after_start;
            }
            None => {
                expanded.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    expanded.push_str(rest);
    expanded
}

/// 判断注册表值是否指向当前可执行文件（Windows 路径不区分大小写）
fn auto_start_path_matches_exe(registered: &str, quoted: bool, exe_path: &[u16]) -> bool {
    if registered.is_empty() {
        return false;
    }
    let current = String::from_utf16_lossy(exe_path).to_lowercase();
    let registered = registered.to_lowercase();
    if registered == current {
        return true;
    }
    if quoted {
        // 引号包裹时内容必须是完整路径本身，不能把参数也算进去
        return false;
    }
    // 未加引号且后跟命令行参数时，整串不会相等；仅当剩余部分以空白开头
    // （即 current 是完整的可执行文件路径）才算匹配，避免 app.exe.bak 之类误判
    registered
        .strip_prefix(current.as_str())
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// 根据注册表值的类型与内容判断是否指向当前程序
///
/// Windows 登录时只展开 `REG_EXPAND_SZ` 中的环境变量，`REG_SZ` 按字面量
/// 执行；因此这里也只对 `REG_EXPAND_SZ` 做展开，否则会把实际启动失败的
/// 字面量 `%LOCALAPPDATA%\...` 误判成已开启。
fn auto_start_value_points_to_exe(
    raw: &[u16],
    data_type: REG_VALUE_TYPE,
    exe_path: &[u16],
) -> bool {
    let (registered, quoted) = parse_auto_start_path(raw);
    let registered = if data_type == REG_EXPAND_SZ {
        expand_auto_start_env(&registered)
    } else {
        registered
    };
    auto_start_path_matches_exe(&registered, quoted, exe_path)
}

/// 读取注册表 Run 值（UTF-16）及其类型，不存在或读取失败时返回 None
fn read_auto_start_value() -> Option<(Vec<u16>, REG_VALUE_TYPE)> {
    let key_path = to_pcwstr(REG_RUN_PATH);
    let value_name = to_pcwstr(REG_VALUE_NAME_STR);
    unsafe {
        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(key_path.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        );
        if result != ERROR_SUCCESS {
            return None;
        }

        let mut data_type = REG_VALUE_TYPE(0);
        // 缓冲需容纳加双引号后的路径：最长 exe 路径(520 字符) + 2 个引号，
        // 取 1024 个 u16（2048 字节）留足余量。直接用 u16 数组而非 u8 数组，
        // 保证后续按 UTF-16 切片读取时内存对齐
        let mut data_buf = [0u16; 1024];
        let mut data_size = std::mem::size_of_val(&data_buf) as u32;

        let result = RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut data_type),
            // 注册表 API 要求按字节传入缓冲指针与长度
            Some(data_buf.as_mut_ptr() as *mut u8),
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        if result != ERROR_SUCCESS || data_size < 2 {
            return None;
        }
        // REG_SZ / REG_EXPAND_SZ 均为 UTF-16；其他类型（如 REG_BINARY）无法代表路径
        if data_type != REG_SZ && data_type != REG_EXPAND_SZ {
            return None;
        }

        // data_size 为写入的字节数；成功时不会超过缓冲容量，这里仍做一次
        // 上限收敛，避免极端情况下切片越界触发 panic
        let len = ((data_size as usize) / 2).min(data_buf.len());
        Some((data_buf[..len].to_vec(), data_type))
    }
}

/// 查询开机自启动状态
///
/// 仅有注册表项还不够：程序移动目录或旧版本卸载残留时，值可能指向已删除的
/// exe，此时必须返回 enabled=false，并标记 stale 供前端提示用户重新开启。
pub fn get_auto_start() -> AutoStartStatus {
    let Some((raw, data_type)) = read_auto_start_value() else {
        return AutoStartStatus {
            enabled: false,
            stale: false,
        };
    };
    let enabled = match get_exe_path_wide() {
        Ok(exe_path) => auto_start_value_points_to_exe(&raw, data_type, &exe_path),
        // 拿不到当前路径时无法判定，按已开启处理，避免误报失效
        Err(_) => true,
    };
    AutoStartStatus {
        enabled,
        stale: !enabled,
    }
}

/// 设置开机自启动
pub fn set_auto_start(enable: bool) -> Result<(), String> {
    // 先取当前 exe 路径再打开注册表键：取路径失败时直接返回，
    // 避免已打开的 HKEY 漏掉 RegCloseKey
    let exe_path = enable.then(|| get_exe_path_wide()).transpose()?;
    let key_path = to_pcwstr(REG_RUN_PATH);
    let value_name = to_pcwstr(REG_VALUE_NAME_STR);
    unsafe {
        let mut hkey = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            windows::core::PCWSTR(key_path.as_ptr()),
            Some(0),
            KEY_WRITE,
            &mut hkey,
        );
        if result != ERROR_SUCCESS {
            return Err(format!("打开注册表键失败: {:?}", result));
        }

        if let Some(exe_path) = exe_path {
            // 双引号包裹完整路径，避免安装目录含空格时注册表 Run 键启动失败；
            // 末尾补 NUL 以满足 REG_SZ 的字符串结束约定
            let value_data = build_auto_start_value(&exe_path);
            // REG_SZ 数据：UTF-16 含 null 终止符，字节切片
            let data =
                std::slice::from_raw_parts(value_data.as_ptr() as *const u8, value_data.len() * 2);
            let result = RegSetValueExW(
                hkey,
                windows::core::PCWSTR(value_name.as_ptr()),
                Some(0),
                REG_SZ,
                Some(data),
            );
            let _ = RegCloseKey(hkey);
            if result != ERROR_SUCCESS {
                return Err(format!("设置注册表值失败: {:?}", result));
            }
            crate::utils::logger::log("config", "已设置开机自启动");
        } else {
            let result = RegDeleteValueW(hkey, windows::core::PCWSTR(value_name.as_ptr()));
            let _ = RegCloseKey(hkey);
            if result != ERROR_SUCCESS {
                // ERROR_FILE_NOT_FOUND (2) 表示值本来不存在，也算成功
                if result.0 != 2 {
                    return Err(format!("删除注册表值失败: {:?}", result));
                }
            }
            crate::utils::logger::log("config", "已取消开机自启动");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quote_exe_path_wide() {
        // 含空格路径（如 Program Files）需被双引号包裹
        let path: Vec<u16> = "C:\\Program Files\\Levitaire\\levitaire.exe"
            .encode_utf16()
            .collect();
        let quoted = quote_exe_path_wide(&path);
        let quoted_str = String::from_utf16(&quoted).unwrap();
        assert_eq!(
            quoted_str,
            "\"C:\\Program Files\\Levitaire\\levitaire.exe\""
        );
        assert_eq!(quoted.first(), Some(&(b'"' as u16)));
        assert_eq!(quoted.last(), Some(&(b'"' as u16)));
        assert_eq!(quoted.len(), path.len() + 2);

        // 无空格路径同样包裹，行为一致
        let plain: Vec<u16> = "C:\\Levitaire\\levitaire.exe".encode_utf16().collect();
        let quoted_plain = quote_exe_path_wide(&plain);
        assert_eq!(
            String::from_utf16(&quoted_plain).unwrap(),
            "\"C:\\Levitaire\\levitaire.exe\""
        );

        // 空路径仅剩两个引号
        let empty: Vec<u16> = Vec::new();
        assert_eq!(
            String::from_utf16(&quote_exe_path_wide(&empty)).unwrap(),
            "\"\""
        );
    }

    #[test]
    fn test_build_auto_start_value_is_nul_terminated() {
        // REG_SZ 必须以 NUL 结尾，否则系统/安全软件可能读成不完整路径
        let path: Vec<u16> = "C:\\Program Files\\Levitaire\\levitaire.exe"
            .encode_utf16()
            .collect();
        let value = build_auto_start_value(&path);

        assert_eq!(value.last(), Some(&0u16));
        assert_eq!(value.iter().filter(|&&c| c == 0).count(), 1);
        // 去掉终止符后即为加引号的路径
        assert_eq!(
            String::from_utf16(&value[..value.len() - 1]).unwrap(),
            "\"C:\\Program Files\\Levitaire\\levitaire.exe\""
        );
    }

    #[test]
    fn test_auto_start_path_matches_exe() {
        let exe: Vec<u16> = "C:\\Program Files\\Levitaire\\levitaire.exe"
            .encode_utf16()
            .collect();
        let (registered, quoted) = parse_auto_start_path(&build_auto_start_value(&exe));
        assert!(auto_start_path_matches_exe(&registered, quoted, &exe));

        // Windows 路径大小写不敏感
        assert!(auto_start_path_matches_exe(
            "c:\\program files\\levitaire\\LEVITAIRE.EXE",
            false,
            &exe
        ));

        // 未加引号且带命令行参数
        assert!(auto_start_path_matches_exe(
            "C:\\Program Files\\Levitaire\\levitaire.exe --minimized",
            false,
            &exe
        ));

        // 引号只包路径、参数在引号外：有效
        assert!(auto_start_path_matches_exe(
            "C:\\Program Files\\Levitaire\\levitaire.exe",
            true,
            &exe
        ));

        // 引号包住“路径 + 参数”：Windows 会把整串当作文件名，实际无法启动
        assert!(!auto_start_path_matches_exe(
            "C:\\Program Files\\Levitaire\\levitaire.exe --minimized",
            true,
            &exe
        ));

        // 旧目录残留路径不应视为已启用
        assert!(!auto_start_path_matches_exe(
            "D:\\Old\\Levitaire\\levitaire.exe",
            false,
            &exe
        ));
        // 仅前缀相同但并非同一文件
        assert!(!auto_start_path_matches_exe(
            "C:\\Program Files\\Levitaire\\levitaire.exe.bak",
            false,
            &exe
        ));
        // 空值
        assert!(!auto_start_path_matches_exe("", false, &exe));
    }

    #[test]
    fn test_parse_auto_start_path() {
        let raw: Vec<u16> = "\"C:\\App\\app.exe\"\0".encode_utf16().collect();
        assert_eq!(
            parse_auto_start_path(&raw),
            ("C:\\App\\app.exe".to_string(), true)
        );
        let raw: Vec<u16> = "  C:\\App\\app.exe  \0".encode_utf16().collect();
        assert_eq!(
            parse_auto_start_path(&raw),
            ("C:\\App\\app.exe".to_string(), false)
        );
        // 引号未闭合：Windows 把引号后整段内容当成文件名，因此保留原文比较
        let raw: Vec<u16> = "\"C:\\App\\app.exe".encode_utf16().collect();
        assert_eq!(
            parse_auto_start_path(&raw),
            ("C:\\App\\app.exe".to_string(), true)
        );
        // 未闭合引号 + 参数：整段都会变成文件名，匹配时自然失败
        let raw: Vec<u16> = "\"C:\\App\\app.exe --minimized".encode_utf16().collect();
        assert_eq!(
            parse_auto_start_path(&raw),
            ("C:\\App\\app.exe --minimized".to_string(), true)
        );

        // 引号只包路径、参数在引号外：解析结果应只含路径（防止误用 rfind）
        let raw: Vec<u16> = "\"C:\\App\\app.exe\" --minimized".encode_utf16().collect();
        assert_eq!(
            parse_auto_start_path(&raw),
            ("C:\\App\\app.exe".to_string(), true)
        );

        // 参数自身带引号时也只能取第一对引号内的路径（防止误用 rfind）
        let raw: Vec<u16> = "\"C:\\App\\app.exe\" \"--minimized\""
            .encode_utf16()
            .collect();
        assert_eq!(
            parse_auto_start_path(&raw),
            ("C:\\App\\app.exe".to_string(), true)
        );

        // 引号包住“路径 + 参数”：整串都会被当成文件名
        let raw: Vec<u16> = "\"C:\\App\\app.exe --minimized\"".encode_utf16().collect();
        assert_eq!(
            parse_auto_start_path(&raw),
            ("C:\\App\\app.exe --minimized".to_string(), true)
        );
    }

    #[test]
    fn test_auto_start_value_points_to_exe_respects_value_type() {
        let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();

        let exe_path = std::env::var("SystemRoot").unwrap() + "\\levitaire.exe";
        let exe: Vec<u16> = exe_path.encode_utf16().collect();

        // 程序自己写入的是 REG_SZ 绝对路径，必须能匹配（否则所有用户都会看到失效提示）
        let raw = wide(&format!("\"{}\"", exe_path));
        assert!(auto_start_value_points_to_exe(&raw, REG_SZ, &exe));

        // REG_SZ 按字面量执行，不展开 %VAR%：即使展开后与当前路径一致也应判失效
        let raw = wide("\"%SystemRoot%\\levitaire.exe\"");
        assert!(!auto_start_value_points_to_exe(&raw, REG_SZ, &exe));

        // REG_EXPAND_SZ 会被系统展开，应能正确匹配
        assert!(auto_start_value_points_to_exe(&raw, REG_EXPAND_SZ, &exe));

        // 未定义变量展开后仍是字面量，判为失效
        let raw = wide("\"%LEVITAIRE_UNDEFINED_VAR%\\levitaire.exe\"");
        assert!(!auto_start_value_points_to_exe(&raw, REG_EXPAND_SZ, &exe));
    }

    #[test]
    fn test_expand_auto_start_env() {
        // 已定义变量被展开（Windows 变量名不区分大小写）
        let expanded = expand_auto_start_env("%SystemRoot%\\System32\\cmd.exe");
        let system_root = std::env::var("SystemRoot").unwrap();
        assert_eq!(expanded, format!("{}\\System32\\cmd.exe", system_root));
        assert_eq!(
            expand_auto_start_env("%systemroot%\\System32\\cmd.exe"),
            format!("{}\\System32\\cmd.exe", system_root)
        );

        // 未定义变量保持原样（与系统行为一致，最终比较会判为失效）
        assert_eq!(
            expand_auto_start_env("%LEVITAIRE_UNDEFINED_VAR%\\app.exe"),
            "%LEVITAIRE_UNDEFINED_VAR%\\app.exe"
        );
        // 无百分号时原样返回
        assert_eq!(
            expand_auto_start_env("C:\\App\\app.exe"),
            "C:\\App\\app.exe"
        );
        // 成对字面量百分号不丢字符（"%%" 输出一个 '%'，后半段按原文继续）
        assert_eq!(expand_auto_start_env("100%%done"), "100%%done");
        // 空变量名后紧跟真实变量：与系统一致，先输出 '%' 再继续展开
        assert_eq!(
            expand_auto_start_env("%%SystemRoot%\\levitaire.exe"),
            format!("%{}\\levitaire.exe", system_root)
        );
    }

    #[test]
    fn test_ai_config_default() {
        let config = AiConfig::default();
        assert!(config.api_key.is_empty());
        assert_eq!(config.base_url, "https://api.anthropic.com");
        assert_eq!(config.model, "claude-sonnet-5");
        assert_eq!(config.api_type, "anthropic");
    }

    #[test]
    fn test_app_config_default_uses_feature_defaults() {
        let config = AppConfig::default();
        assert!(config.screenshot_enabled);
        assert!(config.text_toolbar_enabled);
        assert_eq!(config.system_monitor_interval_ms, 1000);
        assert!(!config.system_monitor_enabled);
        assert_eq!(config.pin_border_color, "#00C8FF");
        assert_eq!(config.pin_border_width, 1);
        assert!(config.tools_autostart.is_empty());
        // 通用工具默认启用：与 registry 的 defaultEnabled 一致，否则升级后
        // 老用户的「通用工具」会在首次同步后端真值时被静默取消勾选。
        assert!(config.utility_hub_enabled);
        assert!(!config.file_shelf_enabled);
    }

    #[test]
    fn test_app_config_file_shelf_enabled_defaults_false_for_legacy_config() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert!(!config.file_shelf_enabled);
    }

    #[test]
    fn test_app_config_utility_hub_enabled_defaults_true_for_legacy_config() {
        // 旧 config.json 没有 utility_hub_enabled 字段：反序列化必须回落到 true，
        // 若回落成 false，升级后 ToolPalette.syncFromBackend 会以后端「未启用」为准，
        // 把用户本来就勾选着的通用工具静默取消勾选。
        // 注意 `ai` 是无 default 的必填字段，JSON 里必须带上，否则 serde 会先报
        // "missing field `ai`"（`{}` 不能用来表示「空配置」）。
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert!(config.utility_hub_enabled);
    }

    #[test]
    fn test_config_manager_utility_hub_enabled_roundtrip() {
        // getter/update 必须读写同一个字段：复制粘贴错字段（例如 getter 读成
        // sticky_notes_enabled）在前端会表现为「开关点不动」，且不报任何错。
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_utility_hub_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: tmp.join("config.json"),
            load_error: None,
        };

        // 默认启用（与 registry 的 defaultEnabled 一致）
        assert!(manager.get_utility_hub_enabled().unwrap());
        manager.update_utility_hub_enabled(false).unwrap();
        assert!(!manager.get_utility_hub_enabled().unwrap());
        manager.update_utility_hub_enabled(true).unwrap();
        assert!(manager.get_utility_hub_enabled().unwrap());
        // 不得串写到其它工具的启用态
        assert!(!manager.get_sticky_notes_enabled().unwrap());
        assert!(manager.get_screenshot_enabled().unwrap());
    }

    #[test]
    fn test_ai_config_serde_roundtrip() {
        let config = AiConfig {
            api_key: "sk-test-123".to_string(),
            base_url: "https://api.openai.com".to_string(),
            model: "gpt-4".to_string(),
            api_type: "openai".to_string(),
            max_tokens: 4096,
        };
        let json = serde_json::to_string(&config).unwrap();
        let decoded: AiConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(config, decoded);
    }

    #[test]
    fn test_ai_config_missing_api_type_defaults() {
        // 模拟旧版本配置文件（没有 api_type 字段）
        let json = r#"{"api_key":"","base_url":"https://api.anthropic.com","model":"claude-3"}"#;
        let config: AiConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.api_type, "anthropic");
        // 旧配置没有 max_tokens：必须回落到自动（0），而不是某个截断值
        assert_eq!(config.max_tokens, 0);
    }

    #[test]
    fn test_app_config_serde_with_encrypted() {
        let config = AppConfig {
            ai: AiConfig {
                api_key: "".to_string(),
                ..Default::default()
            },
            api_key_encrypted: Some("deadbeef".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("api_key_encrypted"));
        let decoded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.api_key_encrypted, Some("deadbeef".to_string()));
    }

    #[test]
    fn test_app_config_serde_without_encrypted() {
        // api_key_encrypted 为 None 时应跳过序列化
        let config = AppConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        assert!(!json.contains("api_key_encrypted"));
    }

    #[test]
    fn test_orb_icon_missing_defaults_to_jellyfish() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.orb_icon, "jellyfish");
    }

    #[test]
    fn test_config_manager_update_orb_icon_validates_value() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_orb_icon_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");
        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path,
            load_error: None,
        };

        assert!(manager.update_orb_icon("invalid".to_string()).is_err());
        assert_eq!(manager.config.lock().unwrap().orb_icon, "jellyfish");

        manager.update_orb_icon("rocket".to_string()).unwrap();
        assert_eq!(manager.config.lock().unwrap().orb_icon, "rocket");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_pin_border_missing_fields_use_defaults() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.pin_border_color, "#00C8FF");
        assert_eq!(config.pin_border_width, 1);
    }

    /// 集成测试：ConfigManager 的保存-加载-加密流程
    /// 使用临时目录，不影响真实配置文件
    #[test]
    fn test_config_manager_save_load_encrypted() {
        let tmp = std::env::temp_dir().join(format!("levitaire_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        // 手动构造 ConfigManager（跳过 get_config_path）
        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        // 设置 API Key 并保存
        let api_config = AiConfig {
            api_key: "sk-test-secret-key".to_string(),
            base_url: "https://api.anthropic.com".to_string(),
            model: "claude-3".to_string(),
            api_type: "anthropic".to_string(),
            max_tokens: 0,
        };
        manager.update_ai_config(api_config).unwrap();

        // 验证文件中不包含明文 API Key
        let file_content = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            !file_content.contains("sk-test-secret-key"),
            "文件中不应包含明文 API Key"
        );
        assert!(
            file_content.contains("api_key_encrypted"),
            "文件应包含加密字段"
        );

        // 重新加载，验证能正确解密
        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(
            loaded.ai.api_key, "sk-test-secret-key",
            "重新加载后 API Key 应正确解密"
        );

        // 清理
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试解密失败时保存配置不会抹掉原加密字段
    #[test]
    fn test_config_load_decrypt_failure_keeps_encrypted_field() {
        let tmp = std::env::temp_dir().join(format!("levitaire_test_keep_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        // 无法解密的密文（结构合法但 DPAPI 解密必然失败）
        let broken_hex = "deadbeef";
        let json = format!(
            r#"{{"ai":{{"api_key":"","base_url":"https://api.anthropic.com","model":"claude-3","api_type":"anthropic"}},"api_key_encrypted":"{}"}}"#,
            broken_hex
        );
        std::fs::write(&config_path, json).unwrap();

        let loaded = ConfigManager::load_config(&config_path);
        assert!(loaded.api_key_decrypt_failed, "解密失败应置位内存标记");
        assert!(loaded.ai.api_key.is_empty());

        // 模拟启动时的无条件保存
        let manager = ConfigManager {
            config: Mutex::new(loaded),
            config_path: config_path.clone(),
            load_error: None,
        };
        manager.save_config().unwrap();

        let file_content = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            file_content.contains(broken_hex),
            "解密失败后保存不得删除 api_key_encrypted，实际内容: {}",
            file_content
        );
        assert!(
            !file_content.contains("api_key_decrypt_failed"),
            "内存标记不得落盘，实际内容: {}",
            file_content
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试解密失败后用户重新填写 Key：新密文覆盖旧值且标记复位
    #[test]
    fn test_config_decrypt_failure_then_new_key_overwrites() {
        let tmp = std::env::temp_dir().join(format!("levitaire_test_rekey_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let json = r#"{"ai":{"api_key":"","base_url":"https://api.anthropic.com","model":"claude-3","api_type":"anthropic"},"api_key_encrypted":"deadbeef"}"#;
        std::fs::write(&config_path, json).unwrap();

        let manager = ConfigManager {
            config: Mutex::new(ConfigManager::load_config(&config_path)),
            config_path: config_path.clone(),
            load_error: None,
        };
        manager
            .update_ai_config(AiConfig {
                api_key: "sk-new-key".to_string(),
                ..Default::default()
            })
            .unwrap();

        let loaded = ConfigManager::load_config(&config_path);
        assert!(!loaded.api_key_decrypt_failed);
        assert_eq!(loaded.ai.api_key, "sk-new-key");

        let file_content = std::fs::read_to_string(&config_path).unwrap();
        assert!(!file_content.contains("deadbeef"), "旧密文应被新密文覆盖");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试解密失败后重填 Key、随后又清空：内存标记必须已复位，清空要真正落盘
    #[test]
    fn test_config_decrypt_failure_rekey_then_clear_removes_encrypted() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_rekey_clear_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let json = r#"{"ai":{"api_key":"","base_url":"https://api.anthropic.com","model":"claude-3","api_type":"anthropic"},"api_key_encrypted":"deadbeef"}"#;
        std::fs::write(&config_path, json).unwrap();

        let manager = ConfigManager {
            config: Mutex::new(ConfigManager::load_config(&config_path)),
            config_path: config_path.clone(),
            load_error: None,
        };
        manager
            .update_ai_config(AiConfig {
                api_key: "sk-new-key".to_string(),
                ..Default::default()
            })
            .unwrap();
        manager
            .update_ai_config(AiConfig {
                api_key: String::new(),
                ..Default::default()
            })
            .unwrap();

        let file_content = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            !file_content.contains("api_key_encrypted"),
            "重填后再清空必须删除加密字段，实际内容: {file_content}"
        );
        let loaded = ConfigManager::load_config(&config_path);
        assert!(loaded.ai.api_key.is_empty());
        assert!(!loaded.api_key_decrypt_failed);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试清空 API Key 时加密字段也被清除
    #[test]
    fn test_config_manager_clear_key_removes_encrypted() {
        let tmp = std::env::temp_dir().join(format!("levitaire_test_clear_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        // 先保存一个有 Key 的配置
        let api_config = AiConfig {
            api_key: "sk-to-be-cleared".to_string(),
            ..Default::default()
        };
        manager.update_ai_config(api_config).unwrap();

        // 清空 Key 后保存
        manager
            .update_ai_config(AiConfig {
                api_key: "".to_string(),
                ..Default::default()
            })
            .unwrap();

        let file_content = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            !file_content.contains("api_key_encrypted"),
            "清空 Key 后加密字段应被移除"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试 md5_length 字段默认值与 serde 往返
    #[test]
    fn test_md5_length_default_and_roundtrip() {
        // 默认值为空串（前端取默认 32）
        let config = AppConfig::default();
        assert_eq!(config.md5_length, "");

        // 序列化含 md5_length，反序列化保持一致
        let config = AppConfig {
            md5_length: "16".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("md5_length"));
        let decoded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.md5_length, "16");
    }

    /// 测试旧配置文件（无 md5_length 字段）加载时取默认空串
    #[test]
    fn test_md5_length_missing_defaults_empty() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.md5_length, "");
    }

    /// 测试 ConfigManager 持久化 md5_length 的保存与加载
    #[test]
    fn test_config_manager_md5_length_save_load() {
        let tmp = std::env::temp_dir().join(format!("levitaire_test_md5_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        manager.update_md5_length("16".to_string()).unwrap();
        assert_eq!(manager.get_md5_length().unwrap(), "16");

        // 重新加载验证持久化
        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(loaded.md5_length, "16");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试 numbering_style 字段默认值与 serde 往返
    #[test]
    fn test_numbering_style_default_and_roundtrip() {
        // 默认值为空串（前端取默认 number-dot）
        let config = AppConfig::default();
        assert_eq!(config.numbering_style, "");

        // 序列化含 numbering_style，反序列化保持一致
        let config = AppConfig {
            numbering_style: "\"number-dot\"".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("numbering_style"));
        let decoded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.numbering_style, "\"number-dot\"");
    }

    /// 测试旧配置文件（无 numbering_style 字段）加载时取默认空串
    #[test]
    fn test_numbering_style_missing_defaults_empty() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.numbering_style, "");
    }

    /// 测试 ConfigManager 持久化 numbering_style 的保存与加载
    #[test]
    fn test_config_manager_numbering_style_save_load() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_numbering_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        manager
            .update_numbering_style("\"letter-dot\"".to_string())
            .unwrap();
        assert_eq!(manager.get_numbering_style().unwrap(), "\"letter-dot\"");

        // 重新加载验证持久化
        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(loaded.numbering_style, "\"letter-dot\"");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试 clear_options 字段默认值与 serde 往返
    #[test]
    fn test_clear_options_default_and_roundtrip() {
        // 默认值为空 Vec（前端取默认全量）
        let config = AppConfig::default();
        assert!(config.clear_options.is_empty());

        let config = AppConfig {
            clear_options: vec!["clear-spaces".to_string(), "clear-newlines".to_string()],
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("clear_options"));
        let decoded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(
            decoded.clear_options,
            vec!["clear-spaces", "clear-newlines"]
        );
    }

    /// 测试旧配置文件（无 clear_options 字段）加载时取默认空 Vec
    #[test]
    fn test_clear_options_missing_defaults_empty() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert!(config.clear_options.is_empty());
    }

    /// 测试 ConfigManager 持久化 clear_options 的保存与加载
    #[test]
    fn test_config_manager_clear_options_save_load() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_clearopts_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        let opts = vec!["clear-spaces".to_string(), "clear-chinese".to_string()];
        manager.update_clear_options(opts.clone()).unwrap();
        assert_eq!(manager.get_clear_options().unwrap(), opts);

        // 重新加载验证持久化
        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(loaded.clear_options, opts);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试 tts_config 字段默认值与 serde 往返
    #[test]
    fn test_tts_config_default_and_roundtrip() {
        // 默认值为空串（前端取默认配置）
        let config = AppConfig::default();
        assert_eq!(config.tts_config, "");

        // 序列化含 tts_config，反序列化保持一致
        let config = AppConfig {
            tts_config: r#"{"rate":"slow","voiceId":"vid","volume":0.8}"#.to_string(),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("tts_config"));
        let decoded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(
            decoded.tts_config,
            r#"{"rate":"slow","voiceId":"vid","volume":0.8}"#
        );
    }

    /// 测试旧配置文件（无 tts_config 字段）加载时取默认空串
    #[test]
    fn test_tts_config_missing_defaults_empty() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.tts_config, "");
    }

    /// 测试 ConfigManager 持久化 tts_config 的保存与加载
    #[test]
    fn test_config_manager_tts_config_save_load() {
        let tmp = std::env::temp_dir().join(format!("levitaire_test_tts_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        let payload = r#"{"rate":"fast","voiceId":"v1","volume":1.0}"#.to_string();
        manager.update_tts_config(payload.clone()).unwrap();
        assert_eq!(manager.get_tts_config().unwrap(), payload);

        // 重新加载验证持久化
        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(loaded.tts_config, payload);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试 search_engine 字段默认值与 serde 往返
    #[test]
    fn test_search_engine_default_and_roundtrip() {
        // 默认值为空串（前端取默认 Bing）
        let config = AppConfig::default();
        assert_eq!(config.search_engine, "");

        // 序列化含 search_engine，反序列化保持一致
        let config = AppConfig {
            search_engine: "baidu".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("search_engine"));
        let decoded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.search_engine, "baidu");
    }

    /// 测试旧配置文件（无 search_engine 字段）加载时取默认空串
    #[test]
    fn test_search_engine_missing_defaults_empty() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.search_engine, "");
    }

    /// 测试 ConfigManager 持久化 search_engine 的保存与加载
    #[test]
    fn test_config_manager_search_engine_save_load() {
        let tmp = std::env::temp_dir().join(format!(
            "levitaire_test_search_engine_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        manager.update_search_engine("google".to_string()).unwrap();
        assert_eq!(manager.get_search_engine().unwrap(), "google");

        // 重新加载验证持久化
        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(loaded.search_engine, "google");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试 window_positions 字段默认值与 serde 往返
    #[test]
    fn test_window_positions_default_and_roundtrip() {
        // 默认为空 map（前端回退到各窗口默认定位）
        let config = AppConfig::default();
        assert!(config.window_positions.is_empty());

        let config = AppConfig {
            window_positions: HashMap::from([(
                "orb".to_string(),
                WindowPosition { x: 123, y: 456 },
            )]),
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("window_positions"));
        let decoded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(
            decoded.window_positions.get("orb"),
            Some(&WindowPosition { x: 123, y: 456 })
        );
    }

    /// 测试旧配置文件（无 window_positions 字段）加载时取默认空 map
    #[test]
    fn test_window_positions_missing_defaults_empty() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert!(config.window_positions.is_empty());
    }

    /// 测试 ConfigManager 持久化窗口位置的保存与加载
    #[test]
    fn test_config_manager_window_position_save_load() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_winpos_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        // 未记忆时返回 None
        assert_eq!(manager.get_window_position("orb").unwrap(), None);

        manager
            .set_window_position("orb", WindowPosition { x: 800, y: 600 })
            .unwrap();
        assert_eq!(
            manager.get_window_position("orb").unwrap(),
            Some(WindowPosition { x: 800, y: 600 })
        );

        // 覆盖已有位置
        manager
            .set_window_position("monitor-overlay", WindowPosition { x: 10, y: 20 })
            .unwrap();
        manager
            .set_window_position("orb", WindowPosition { x: 900, y: 700 })
            .unwrap();
        assert_eq!(
            manager.get_window_position("orb").unwrap(),
            Some(WindowPosition { x: 900, y: 700 })
        );

        // 重新加载验证持久化
        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(
            loaded.window_positions.get("orb"),
            Some(&WindowPosition { x: 900, y: 700 })
        );
        assert_eq!(
            loaded.window_positions.get("monitor-overlay"),
            Some(&WindowPosition { x: 10, y: 20 })
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 测试 ConfigManager 清除窗口位置记忆
    #[test]
    fn test_config_manager_reset_window_position() {
        let tmp = std::env::temp_dir().join(format!(
            "levitaire_test_reset_winpos_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        // 未记忆时清除不应报错
        manager.reset_window_position("orb").unwrap();
        assert_eq!(manager.get_window_position("orb").unwrap(), None);

        // 记忆后清除
        manager
            .set_window_position("orb", WindowPosition { x: 800, y: 600 })
            .unwrap();
        manager
            .set_window_position("monitor-overlay", WindowPosition { x: 10, y: 20 })
            .unwrap();
        manager.reset_window_position("orb").unwrap();
        assert_eq!(manager.get_window_position("orb").unwrap(), None);
        assert_eq!(
            manager.get_window_position("monitor-overlay").unwrap(),
            Some(WindowPosition { x: 10, y: 20 })
        );

        // 重新加载验证持久化
        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(loaded.window_positions.get("orb"), None);
        assert_eq!(
            loaded.window_positions.get("monitor-overlay"),
            Some(&WindowPosition { x: 10, y: 20 })
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 音效反馈：默认全部走「关 / 标准 / 45%」。
    #[test]
    fn test_quick_input_sound_defaults() {
        let config = AppConfig::default();
        assert!(
            !config.quick_input_sound_enabled,
            "音效默认必须是关的：转盘会被高频唤起，声音应由用户主动打开"
        );
        assert_eq!(config.quick_input_sound_style, SOUND_STYLE_STANDARD);
        assert_eq!(config.quick_input_sound_volume, 45);
    }

    /// 旧配置（没有这三个字段）加载时回落默认值，而不是报错或缺字段。
    #[test]
    fn test_quick_input_sound_missing_fields_use_defaults() {
        let json = r#"{"ai":{"api_key":"","base_url":"","model":"","api_type":"anthropic"}}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert!(!config.quick_input_sound_enabled);
        assert_eq!(config.quick_input_sound_style, SOUND_STYLE_STANDARD);
        assert_eq!(config.quick_input_sound_volume, 45);
    }

    /// 风格归一化：非法串一律回退 standard。
    ///
    /// 这条很关键 —— 脏值一旦落库，`set_sound_config` 会把它当成 standard，
    /// 用户就再也关不掉刻度音；回退 standard 至少是「有声音且可预期」的状态。
    #[test]
    fn test_normalize_sound_style_falls_back_to_standard() {
        // 两个合法值原样返回
        assert_eq!(normalize_sound_style("minimal"), SOUND_STYLE_MINIMAL);
        assert_eq!(normalize_sound_style("standard"), SOUND_STYLE_STANDARD);
        // none 是内部哨兵，也必须能被识别（陈旧配置里可能有它）
        assert_eq!(normalize_sound_style("none"), SOUND_STYLE_NONE);
        // 大小写与空白容错
        assert_eq!(normalize_sound_style("  MINIMAL  "), SOUND_STYLE_MINIMAL);
        assert_eq!(normalize_sound_style("Standard"), SOUND_STYLE_STANDARD);
        // 非法值回退，绝不原样返回
        for bad in ["", "loud", "Nonee", "静音", "0"] {
            assert_eq!(
                normalize_sound_style(bad),
                SOUND_STYLE_STANDARD,
                "非法风格 {bad:?} 应回退 standard"
            );
        }
    }

    /// 风格落库时写的是归一化后的值：脏值不会被持久化。
    #[test]
    fn test_config_manager_sound_style_persists_normalized_value() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_qisound_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        // 脏值不应被写入字段本身，落库的是 standard
        manager
            .update_quick_input_sound_style("LOUD!!".to_string())
            .unwrap();
        assert_eq!(
            manager.get_quick_input_sound_style().unwrap(),
            SOUND_STYLE_STANDARD
        );

        manager
            .update_quick_input_sound_style("MINIMAL".to_string())
            .unwrap();
        assert_eq!(
            manager.get_quick_input_sound_style().unwrap(),
            SOUND_STYLE_MINIMAL
        );

        // 重新加载验证持久化的就是归一化值
        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(loaded.quick_input_sound_style, SOUND_STYLE_MINIMAL);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 音量越界必须夹取到 0-100，不能持久化出越界值。
    #[test]
    fn test_config_manager_sound_volume_clamps() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_qisoundvol_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        manager.update_quick_input_sound_volume(999).unwrap();
        assert_eq!(manager.get_quick_input_sound_volume().unwrap(), 100);
        manager.update_quick_input_sound_volume(0).unwrap();
        assert_eq!(manager.get_quick_input_sound_volume().unwrap(), 0);
        manager.update_quick_input_sound_volume(70).unwrap();
        assert_eq!(manager.get_quick_input_sound_volume().unwrap(), 70);

        let loaded = ConfigManager::load_config(&config_path);
        assert_eq!(loaded.quick_input_sound_volume, 70);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 开关的 getter/setter 必须读写同一字段 —— 复制粘贴错字段会让开关「点不动」且不报错。
    #[test]
    fn test_config_manager_sound_enabled_roundtrip_is_isolated() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_qisoundon_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager {
            config: Mutex::new(AppConfig::default()),
            config_path: config_path.clone(),
            load_error: None,
        };

        assert!(!manager.get_quick_input_sound_enabled().unwrap());
        manager.update_quick_input_sound_enabled(true).unwrap();
        assert!(manager.get_quick_input_sound_enabled().unwrap());
        // 不得串写到其它快速输入开关
        manager.update_quick_input_sound_enabled(false).unwrap();
        assert!(!manager.get_quick_input_sound_enabled().unwrap());
        assert!(manager.get_quick_input_sound_style().is_ok());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 配置内容损坏时必须先旁置备份原文件，再用默认配置启动。
    #[test]
    fn test_corrupt_config_is_backed_up_before_writing_defaults() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_corrupt_{}", std::process::id()));
        // 同名目录可能残留自上次运行（PID 会复用），先清空再断言备份数量。
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");
        let original = "{ this is not valid json";
        std::fs::write(&config_path, original).unwrap();

        let manager = ConfigManager::from_path(config_path.clone());
        let notice = manager.load_notice().expect("损坏备份后必须提示用户");
        assert!(notice.contains("已备份"), "提示应说明已备份: {notice}");
        assert!(
            !manager
                .load_error
                .as_ref()
                .expect("应有加载结论")
                .is_readonly(),
            "备份成功后应允许继续写入"
        );
        assert!(
            !manager.is_reliable(),
            "从默认值重建的配置不代表用户设置，不能用来做不可逆决策"
        );

        // 原内容必须留在备份里，新文件是默认配置。
        let backups: Vec<_> = std::fs::read_dir(&tmp)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("config.json.bak-"))
            .collect();
        assert_eq!(backups.len(), 1, "应生成且仅生成一份备份");
        assert_eq!(
            std::fs::read_to_string(tmp.join(&backups[0])).unwrap(),
            original,
            "备份必须保留原文件内容"
        );
        let reloaded = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            serde_json::from_str::<AppConfig>(&reloaded).is_ok(),
            "原路径应写入合法默认配置"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 首次使用（文件不存在）与正常加载的配置都应可信、可写：
    /// 此时默认值就是应有的值，只读/损坏才有问题。
    #[test]
    fn test_healthy_or_missing_config_is_reliable() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_reliable_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        // 第一次启动：文件不存在，写入默认配置。
        let manager = ConfigManager::from_path(config_path.clone());
        assert!(manager.is_reliable());
        assert!(!manager.is_readonly());

        // 再次启动：读到正常文件，同样可信。
        let manager = ConfigManager::from_path(config_path);
        assert!(manager.is_reliable());
        assert!(!manager.is_readonly());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 配置读不出来时进入只读：不得用默认值覆盖原文件，任何保存都要报错。
    #[test]
    fn test_unreadable_config_enters_read_only() {
        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_readonly_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::create_dir_all(&tmp);
        // 用目录占位模拟「文件在、但读取失败」。
        let config_path = tmp.join("config.json");
        std::fs::create_dir_all(&config_path).unwrap();

        let manager = ConfigManager::from_path(config_path.clone());
        assert!(manager.load_notice().is_some(), "读取失败必须报告原因");
        assert!(manager.save_config().is_err(), "只读模式必须拒绝保存");
        assert!(
            manager.update_orb_icon("rocket".to_string()).is_err(),
            "只读模式必须拒绝修改"
        );
        assert!(config_path.is_dir(), "原路径不得被默认配置覆盖");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 复现验收场景：配置文件被独占锁住时启动，原文件内容必须原样保留。
    #[cfg(windows)]
    #[test]
    fn test_locked_config_is_left_untouched() {
        use std::os::windows::fs::OpenOptionsExt;

        let tmp =
            std::env::temp_dir().join(format!("levitaire_test_locked_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");
        let original = AppConfig::default();
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&original).unwrap(),
        )
        .unwrap();

        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&config_path)
            .unwrap();

        let manager = ConfigManager::from_path(config_path.clone());
        assert!(manager.load_notice().is_some(), "被占用时必须报告原因");
        assert!(manager.save_config().is_err(), "被占用时必须拒绝写回");

        drop(lock);
        let after = std::fs::read_to_string(&config_path).unwrap();
        assert_eq!(
            serde_json::to_string_pretty(&original).unwrap(),
            after,
            "原配置文件不得被默认值覆盖"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// AI 配置落盘失败时不得改变内存配置，否则运行中的请求会发往未保存的新地址。
    #[test]
    fn test_update_ai_config_rolls_back_when_save_fails() {
        let tmp = std::env::temp_dir().join(format!(
            "levitaire_test_ai_rollback_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::create_dir_all(&tmp);
        let config_path = tmp.join("config.json");

        let manager = ConfigManager::from_path(config_path.clone());
        let original = manager.get_ai_config().unwrap();
        let mut updated = original.clone();
        updated.base_url = "http://127.0.0.1:2".to_string();

        // 用目录占位原文件，让临时文件替换必然失败。
        std::fs::remove_file(&config_path).unwrap();
        std::fs::create_dir_all(&config_path).unwrap();

        assert!(
            manager.update_ai_config(updated.clone()).is_err(),
            "落盘失败必须返回错误"
        );
        assert_eq!(
            manager.get_ai_config().unwrap(),
            original,
            "保存失败后内存配置必须保持原值"
        );

        // 解除写盘限制后重试，新配置才应生效。
        std::fs::remove_dir_all(&config_path).unwrap();
        manager.update_ai_config(updated.clone()).unwrap();
        assert_eq!(manager.get_ai_config().unwrap(), updated);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
