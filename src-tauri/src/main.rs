// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// ONNX Runtime DLL 加载：开发模式在仓库 libs/ 目录，发布模式在 exe 同目录（由 tauri resources 打包）。
// ort 的 load-dynamic feature 在首次调用 ort::api() 时自动加载 DLL，
// 查找优先级: ORT_DYLIB_PATH 环境变量 > 仓库 libs/（开发模式）> exe 同目录 > exe/resources。
fn init_ort_dylib() {
    use std::path::PathBuf;
    let candidates: &[fn() -> Option<PathBuf>] = &[
        // 1. ORT_DYLIB_PATH 环境变量（用户显式指定，最高优先级）
        || {
            let raw = std::env::var("ORT_DYLIB_PATH").ok()?;
            if raw.is_empty() {
                return None;
            }
            let path = PathBuf::from(raw);
            // 必须是文件：指向目录时 ort 依然加载失败，不能当作已找到
            if path.is_absolute() {
                return path.is_file().then_some(path);
            }
            // 与 ort 的解析保持一致：相对路径优先按 exe 同目录解析，其次当前工作目录。
            // 只按当前目录判断会把 exe 旁边的有效 DLL 误判为缺失。
            let exe_relative = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join(&path)));
            if let Some(candidate) = exe_relative {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
            path.is_file().then_some(path)
        },
        // 2. 仓库 libs/ 目录（开发模式 cargo tauri dev）
        || {
            let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("libs")
                .join("onnxruntime.dll");
            p.is_file().then_some(p)
        },
        // 3. 发布包：DLL 可能在 exe 同目录，也可能被 Tauri 放到 exe/resources/。
        || {
            let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
            [
                exe_dir.join("onnxruntime.dll"),
                exe_dir.join("resources").join("onnxruntime.dll"),
            ]
            .into_iter()
            .find(|p| p.is_file())
        },
    ];
    for candidate in candidates {
        if let Some(path) = candidate() {
            std::env::set_var("ORT_DYLIB_PATH", &path);
            crate::utils::logger::log("ort", &format!("ONNX Runtime DLL: {}", path.display()));
            return;
        }
    }
    // 未找到本地 DLL。ort 在 load-dynamic 模式下遇到缺失的 DLL 会 panic 或卡在
    // 系统加载器里（例如命中系统目录中版本不兼容的 onnxruntime.dll），不会返回 Err，
    // 因此显式告知 OCR 模块跳过 PaddleOCR，让 Windows 内置 OCR 兜底生效。
    crate::utils::logger::log("ort", "未找到本地 onnxruntime.dll，OCR 将跳过 PaddleOCR");
    crate::ocr::mark_ort_dylib_missing();
}

mod ai;
mod automation;
mod clipboard;
mod commands;
mod config;
mod disk_cleanup;
mod hooks;
mod monitor;
mod ocr;
mod pomodoro;
mod quick_input;
mod recording;
mod screenshot;
mod scroll_capture;
mod scroll_navigation;
mod shelf;
mod sound;
mod sticky_note;
mod timer;
mod todo;
mod tts;
mod updater;
mod utils;
mod webview_hardening;
mod window_pin;

use tauri::{
    tray::{MouseButton, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager,
};

const APP_ICON_PNG: &[u8] = include_bytes!("../icons/icon.png");

/// The native application icon is bundled with the installer. Keep tray and
/// title-bar surfaces branded consistently, regardless of orb preferences.
pub(crate) fn app_icon_image() -> tauri::image::Image<'static> {
    let source = image::load_from_memory(APP_ICON_PNG)
        .expect("bundled application icon is invalid")
        .to_rgba8();
    let resized = image::imageops::resize(&source, 32, 32, image::imageops::FilterType::Lanczos3);
    tauri::image::Image::new_owned(resized.into_raw(), 32, 32)
}

fn main() {
    utils::logger::init();
    // 初始化 ONNX Runtime DLL 搜索路径（ort load-dynamic 模式，在 OCR 线程前调用）
    init_ort_dylib();

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        // 单实例限制：第二个实例启动时直接退出，并激活已有实例
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            // 第二个实例启动 = 用户想把已有实例叫出来。显隐必须走统一入口，
            // 否则钩子热区会与真实可见性脱节（隐藏的球仍能被点到）。
            utils::logger::log("lifecycle", "single-instance activation");
            crate::commands::apply_orb_visibility(app, true);
            if let Some(window) = app.get_webview_window("orb") {
                let _ = window.set_focus();
            }
        }))
        // 在线更新：由 tauri-plugin-updater 提供，版本检查 endpoint 与签名公钥
        // 见 tauri.conf.json 的 plugins.updater。
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            // 清理上次运行遗留的贴图临时文件
            crate::screenshot::pin::cleanup_stale_temp_files();
            // 清理上次运行遗留的录屏临时文件（崩溃或直接退出时不会删除）
            crate::recording::init_temp_session();

            // 初始化配置管理器
            let config_manager = config::ConfigManager::new();

            // 一次性读取启动时需要的所有配置（减少加锁次数）
            let startup_config = config_manager.get_startup_config()?;

            // 使用配置中的 AI 设置初始化 AI 服务
            // 环境变量仅在配置值为空时作为 fallback，不写回配置文件
            let mut ai_config = startup_config.ai_config;

            if ai_config.api_key.is_empty() {
                if let Ok(key) = std::env::var("LEVITAIRE_AI_API_KEY") {
                    ai_config.api_key = key;
                }
            }
            if ai_config.base_url.is_empty() {
                if let Ok(url) = std::env::var("LEVITAIRE_AI_BASE_URL") {
                    ai_config.base_url = url;
                }
            }
            if ai_config.model.is_empty() {
                if let Ok(model) = std::env::var("LEVITAIRE_AI_MODEL") {
                    ai_config.model = model;
                }
            }

            let ai_service = ai::AiService::new(ai_config);
            app.manage(ai_service);

            // 初始化截图启用标志（热键触发时检查）
            hooks::hotkey::set_screenshot_enabled(startup_config.screenshot_enabled);
            hooks::hotkey::set_slot_enabled(
                hooks::hotkey::HotkeySlotId::Sketch,
                startup_config.sketch_enabled,
            );
            let startup_sketch_hotkey = startup_config.sketch_hotkey.clone();
            // 草稿同样只在启用时注册（禁用时不占用组合键）
            if startup_config.sketch_enabled && !startup_sketch_hotkey.is_empty() {
                std::thread::spawn(move || {
                    for _ in 0..40 {
                        match hooks::hotkey::register_hotkey(
                            hooks::hotkey::HotkeySlotId::Sketch,
                            &startup_sketch_hotkey,
                        ) {
                            Ok(_) => break,
                            Err(error) if error == "热键线程未就绪" => {
                                std::thread::sleep(std::time::Duration::from_millis(50))
                            }
                            Err(error) => {
                                crate::utils::logger::log(
                                    "hotkey",
                                    &format!("草稿快捷键注册失败: {}", error),
                                );
                                break;
                            }
                        }
                    }
                });
            }
            // 初始化文字工具栏启用标志（鼠标钩子选区检测时检查）
            hooks::mouse::set_text_toolbar_enabled(startup_config.text_toolbar_enabled);

            // 初始化录屏启用标志
            hooks::hotkey::set_slot_enabled(
                hooks::hotkey::HotkeySlotId::Recording,
                startup_config.recording_enabled,
            );
            hooks::hotkey::set_slot_enabled(
                hooks::hotkey::HotkeySlotId::TodoQuickAdd,
                startup_config.todo_enabled,
            );
            let startup_todo_quick_add_hotkey = startup_config.todo_quick_add_hotkey.clone();
            if startup_config.todo_enabled && !startup_todo_quick_add_hotkey.is_empty() {
                std::thread::spawn(move || {
                    for _ in 0..40 {
                        match hooks::hotkey::register_hotkey(
                            hooks::hotkey::HotkeySlotId::TodoQuickAdd,
                            &startup_todo_quick_add_hotkey,
                        ) {
                            Ok(_) => return,
                            Err(error) if error == "热键线程未就绪" => {
                                std::thread::sleep(std::time::Duration::from_millis(50));
                            }
                            Err(error) => {
                                crate::utils::logger::log(
                                    "hotkey",
                                    &format!("待办快速添加快捷键注册失败: {}", error),
                                );
                                return;
                            }
                        }
                    }
                });
            }

            // 初始化快速输入转盘触发键（启用且键有效时设置 vk_code）
            {
                // 先应用历史保留条数，再从本地文件恢复，确保旧历史按新设置裁剪。
                let qi_history_enabled = config_manager
                    .get_quick_input_history_enabled()
                    .unwrap_or(true);
                quick_input::set_history_enabled(qi_history_enabled);
                let qi_history_limit = config_manager
                    .get_quick_input_history_limit()
                    .unwrap_or(quick_input::HISTORY_DEFAULT_LIMIT);
                quick_input::set_history_limit(qi_history_limit);
                quick_input::load_history();
                let qi_enabled = config_manager.get_quick_input_enabled().unwrap_or(false);
                // 工具停用时剪贴板监听不得记录历史；该值必须在监听线程启动前写入。
                quick_input::set_tool_enabled(qi_enabled);
                let qi_key = config_manager
                    .get_quick_input_trigger_key()
                    .unwrap_or_default();
                let qi_key = if qi_key.is_empty() {
                    "CapsLock".to_string()
                } else {
                    qi_key
                };
                let vk = if qi_enabled {
                    quick_input::parse_trigger_key(&qi_key).unwrap_or(0)
                } else {
                    0
                };
                quick_input::set_trigger_vk(vk);
                // 同步触发模式（默认单击切换：键有效时转盘才被唤起，模式需与配置一致）
                let qi_mode = config_manager
                    .get_quick_input_mode()
                    .unwrap_or_else(|_| "click".to_string());
                quick_input::set_mode(if qi_mode == "hold" {
                    quick_input::MODE_HOLD
                } else {
                    quick_input::MODE_CLICK
                });
                // 同步音效配置：三个值必须一次性全读出来，否则未读的那项会停在默认值
                // （例如用户开了音效、但风格读的是默认 —— 若默认恰为 none 就会静音）。
                quick_input::set_sound_config(
                    config_manager
                        .get_quick_input_sound_enabled()
                        .unwrap_or(false),
                    &config_manager
                        .get_quick_input_sound_style()
                        .unwrap_or_else(|_| "standard".to_string()),
                    config_manager.get_quick_input_sound_volume().unwrap_or(45),
                );
                // 启用时预创建转盘 overlay 窗口，确保键盘钩子触发 begin_wheel 时
                // emit_to("quick-input-overlay") 能找到目标。窗口已存在时为空操作。
                if qi_enabled {
                    quick_input::ensure_window(app.handle()).ok();
                }
            }

            app.manage(config_manager);
            // 截图全屏画面缓存（进入截图模式时填充，退出时清空）
            app.manage(screenshot::ScreenCache::default());
            app.manage(scroll_capture::LongCaptureState::default());

            // PaddleOCR 模型随安装包分发，优先使用 resource_dir/ocr；
            // 若资源不存在，paddle_ocr 会回退到用户数据目录以兼容旧版本。
            if let Ok(resource_dir) = app.path().resource_dir() {
                let model_dir = resource_dir.join("ocr");
                if model_dir.is_dir() {
                    std::env::set_var("LEVITAIRE_OCR_MODEL_DIR", &model_dir);
                    crate::utils::logger::log(
                        "ocr",
                        &format!("使用安装包内 OCR 模型目录: {}", model_dir.display()),
                    );
                }
            }

            // 初始化钩子管理器
            let hook_manager = hooks::HookManager::new();
            app.manage(hook_manager);

            // 初始化剪贴板管理器
            let clipboard_manager = clipboard::ClipboardManager::new();
            app.manage(clipboard_manager);

            // 初始化 TTS 朗读状态（持有当前播放的 MediaPlayer）
            app.manage(tts::TtsState::default());

            // Todo data is independent from config.json and survives all overlay windows.
            app.manage(todo::TodoStore::new());
            todo::start_scheduler(app.handle().clone());

            // 便利贴数据独立于 config.json，窗口按需创建/销毁，数据长期保留。
            app.manage(sticky_note::NoteStore::new());
            // 暂存架只注册空壳，旧版本 Roaming → Local 的副本迁移（最多 2GB，
            // 跨卷是纯 IO）与清单读取放到后台线程：窗口、托盘、鼠标钩子都不等它。
            // 迁移完成前读取暂存架会等待同一个结果（见 ShelfStore::warm_up），
            // 拖放目标则直接拒绝拖入，避免在 OLE 主线程上同步等待。
            app.manage(shelf::ShelfStore::load_default());
            {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    handle.state::<shelf::ShelfStore>().warm_up();
                });
            }

            // 初始化系统监控状态（采集线程随监控窗口开关启停，此处仅注册 state）
            app.manage(monitor::MonitorState::default());

            // 初始化番茄钟状态（计时线程随 start/stop 启停，此处仅注册 state）。
            // 启动时从持久化配置恢复用户设置（时长、提醒方式等），避免重启后
            // 回退默认配置、与设置页显示不一致；配置缺失或损坏时回退默认值。
            let pomodoro_state = {
                let state = pomodoro::PomodoroState::default();
                if let Ok(config_json) = app.state::<config::ConfigManager>().get_pomodoro_config()
                {
                    if let Ok(config) =
                        serde_json::from_str::<pomodoro::PomodoroConfig>(&config_json)
                    {
                        state.set_config(config);
                    }
                }
                state
            };
            app.manage(pomodoro_state);

            app.manage(timer::TimerState::new());
            timer::start_scheduler(app.handle().clone());

            // 初始化录屏状态（录制线程随录制开关启停，此处仅注册 state）
            app.manage(recording::RecordingState::default());

            // 初始化在线更新状态，并启动后台周期检测：
            // 首次延迟检查 + 每 24h 复检；检测到新版本时**静默下载**，下载完成
            // 才由 update-prompt 窗口提示「已就绪，点击即装」（见 updater/mod.rs）。
            app.manage(updater::UpdaterState::default());
            updater::start_periodic_check(app.handle().clone());

            // 系统清理：启动时加载规则表（资源目录里的副本优先，校验不过回退内置表）。
            // 加载失败不 panic —— 把错误存进状态，让面板直接把原因展示给用户，
            // 而不是让整个应用起不来（一个可选的清理工具不该有这种权力）。
            let cleanup_rules = app
                .path()
                .resource_dir()
                .map_err(|e| e.to_string())
                .and_then(|dir| {
                    disk_cleanup::rules::load_effective(Some(&dir)).map_err(|e| e.to_string())
                });
            match &cleanup_rules {
                Ok(rules) => crate::utils::logger::log(
                    "disk-cleanup",
                    &format!("规则表已加载：{} 条", rules.len()),
                ),
                Err(e) => crate::utils::logger::log(
                    "disk-cleanup",
                    &format!("规则表加载失败，清理功能不可用：{e}"),
                ),
            }
            app.manage(disk_cleanup::CleanState::new(cleanup_rules));
            // 审计日志到期清理（90 天 / 最近 100 次），别让它长期累积成隐私面
            disk_cleanup::audit::prune();
            // 隔离区到期清理。保留期从配置读。
            //
            // ★ 配置**没有可靠加载**时不做自动清理（0 = 不清理）：读取失败或内容
            //   损坏都会让内存里变成默认配置，7 天可能覆盖用户设置的 0（永不自动删）
            //   或 30 天；拿它做永久删除，等于用一次加载事故改变保留语义。
            //   跳过只是推迟，下次配置能正常读出时再清理。
            let quarantine_days = match app.try_state::<config::ConfigManager>() {
                Some(manager) if manager.is_reliable() => {
                    manager.get_system_cleaner_quarantine_days().unwrap_or(0)
                }
                _ => 0,
            };

            // 旧版本的隔离区、便签图片、OCR 模型、安装包缓存都在 Roaming，
            // 首次升级时可能有数 GB，且跨卷复制是纯 IO。这里统一丢到后台线程，
            // 不阻塞 setup 与窗口创建；各模块内部用 OnceLock 保证只迁移一次，
            // 首次真正用到该目录的调用方会等待同一个迁移结果。
            let migrate_handle = app.handle().clone();
            std::thread::spawn(move || {
                disk_cleanup::quarantine::ensure_migrated();
                // 保留期为 0 时 purge_expired 会提前返回，不能指望它触发迁移，
                // 所以迁移与清理都显式排在这里。
                //
                // ★ 到期清理会改写清单、删除内容，必须与「扫描 / 发现 / 恢复 /
                //   彻底删除 / 清空 / 清理任务」共用 I9 闸门：清单是读-改-写，并发
                //   会互相覆盖，甚至把用户正在恢复的那份副本删掉。
                //
                //   先立即试一次：多数启动时闸门是空的，也能**尽早**释放隔离区空间
                //   （下面的 OCR/图片迁移还要往 Local 写东西，盘快满时顺序有意义）。
                //   抢不到不能直接丢弃 —— 占用发现、手动隔离、恢复等任务结束时并
                //   不会补跑到期清理 —— 先把其它迁移做完，再排队等闸门空出来。
                let state = migrate_handle.state::<disk_cleanup::CleanState>();
                // 维护标记的 RAII：`purge_expired` 万一 panic，手工清除会被跳过 ——
                // 界面会永远停在「维护中」、所有操作被禁用。Drop 保证异常路径也能
                // 清标记并推一次状态（与 I9 闸门用 RAII 的理由相同）。
                struct MaintenanceFlag<'a> {
                    state: &'a disk_cleanup::CleanState,
                    app: &'a tauri::AppHandle,
                }
                impl Drop for MaintenanceFlag<'_> {
                    fn drop(&mut self) {
                        self.state.set_maintenance(false);
                        disk_cleanup::publish(self.app);
                    }
                }
                let try_purge = |state: &disk_cleanup::CleanState| {
                    // 0 = 不自动清理（用户设置，或配置未可靠加载时的保守取值）。
                    // 不抢闸、不推维护状态，避免为一次空操作打断用户。
                    if quarantine_days == 0 {
                        return true;
                    }
                    let Some(gate) = disk_cleanup::BusyGuard::acquire(state) else {
                        return false;
                    };
                    // 维护不改变 phase，但界面必须知道「现在不能发起新操作」，
                    // 否则用户点扫描会收到「已有任务在进行中」而界面显示空闲。
                    // 先挂上 RAII 守卫再推状态：连 publish 本身出问题也能恢复标记。
                    state.set_maintenance(true);
                    let maintenance = MaintenanceFlag {
                        state,
                        app: &migrate_handle,
                    };
                    disk_cleanup::publish(&migrate_handle);
                    disk_cleanup::quarantine::purge_expired(quarantine_days);
                    // 先放闸再清维护标记：恢复操作前闸门必须已经可用。
                    drop(gate);
                    drop(maintenance);
                    true
                };
                let mut purged = try_purge(&state);

                let _ = sticky_note::images_dir(&migrate_handle);
                updater::ensure_cache_migrated();
                ocr::paddle_ocr::ensure_model_dir_migrated();

                while !purged {
                    purged = try_purge(&state);
                    if !purged {
                        std::thread::sleep(std::time::Duration::from_secs(10));
                    }
                }
            });

            // 看门狗：低频后台比对快照，把"正在失控"的目录自动浮出来（§11）。
            // 它**一个字节都不删**，只发通知；默认关闭，用户在设置里打开。
            disk_cleanup::watchdog::start(app.handle().clone());

            // OCR 服务改为首次实际使用时懒加载（见 ocr::ensure_ocr_service），
            // 启动时不再加载模型，避免占用内存与启动开销。

            // settings 和 palette 窗口的关闭拦截已移至 show_settings/show_palette 命令中
            // （延迟创建窗口时，在首次 show 时注册关闭拦截）

            let tray_icon = app_icon_image();
            let _tray = TrayIconBuilder::with_id("main-tray")
                .icon(tray_icon.clone())
                .tooltip("Levitaire")
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    match event.id().as_ref() {
                        "toggle_orb" => {
                            if crate::commands::is_orb_ready() {
                                if let Some(window) = app.get_webview_window("orb") {
                                    let visible = window.is_visible().unwrap_or(false);
                                    crate::commands::apply_orb_visibility(app, !visible);
                                }
                            }
                        }
                        "show_settings" => {
                            // 在独立线程中调用 async 命令，
                            // 避免 WebviewWindowBuilder::build() 在 Windows 主线程上死锁
                            let handle = app.clone();
                            std::thread::spawn(move || {
                                tauri::async_runtime::block_on(async {
                                    let _ = crate::commands::show_settings(handle).await;
                                });
                            });
                        }
                        "quit" => {
                            utils::logger::log("lifecycle", "tray quit requested");
                            // 退出时取消正在跑的清理任务：半途被杀会留下「删了一半」的目录树
                            if let Some(state) = app.try_state::<disk_cleanup::CleanState>() {
                                state.request_cancel();
                            }
                            crate::hooks::mouse::stop_color_pick();
                            crate::hooks::mouse::stop_window_pin();
                            // 置顶状态写在**目标窗口**身上：不主动撤销的话，进程退出后
                            // 会留下几扇「永远在最前」的窗口，用户还查不到是谁干的。
                            crate::window_pin::cleanup();
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(move |tray, event| {
                    match &event {
                        TrayIconEvent::Enter { .. } | TrayIconEvent::Leave { .. } => return,
                        _ => {}
                    }
                    if let TrayIconEvent::Click {
                        button: MouseButton::Right,
                        button_state: tauri::tray::MouseButtonState::Up,
                        position,
                        ..
                    } = event
                    {
                        let _ = tray.app_handle().emit(
                            "tray-context-menu-request",
                            serde_json::json!({
                                "source": "tray",
                                "x": position.x,
                                "y": position.y,
                            }),
                        );
                        return;
                    }
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: tauri::tray::MouseButtonState::Up,
                        ..
                    } = event
                    {
                        // 左键点击托盘图标：切换浮球显示
                        let app = tray.app_handle();
                        if crate::commands::is_orb_ready() {
                            if let Some(window) = app.get_webview_window("orb") {
                                let visible = window.is_visible().unwrap_or(false);
                                // 注意：orb 窗口是 setFocusable(false)，不要 set_focus()
                                crate::commands::apply_orb_visibility(app, !visible);
                            }
                        }
                    }
                })
                .build(app)?;

            // 启动剪贴板监听器（将 Ctrl+C、右键复制、应用内复制等所有来源的
            // 剪贴板文本变化追加到快速输入转盘历史）
            clipboard::listener::start_clipboard_listener();

            // 启动鼠标钩子
            let app_handle = app.handle().clone();
            std::thread::spawn(move || {
                hooks::start_mouse_hook(app_handle);
            });

            // 启动键盘钩子（Ctrl+C 检测，作为补充触发方式）
            let app_handle_kb = app.handle().clone();
            std::thread::spawn(move || {
                hooks::start_keyboard_hook(app_handle_kb);
            });

            // 启动全局热键监听线程（截图快捷键）
            let app_handle_hk = app.handle().clone();
            hooks::hotkey::start_hotkey_thread(app_handle_hk);

            // 启动时按配置注册截图热键（热键线程的消息窗口需先就绪）
            // 工具已禁用就不注册：RegisterHotKey 是进程级独占，注册着就等于占住了
            // 这个组合键，本进程不响应、别的程序也按不了。
            let startup_hotkey = startup_config.screenshot_hotkey;
            if startup_config.screenshot_enabled && !startup_hotkey.is_empty() {
                std::thread::spawn(move || {
                    // 轮询等待热键线程就绪（最多约 2 秒）
                    for _ in 0..40 {
                        match hooks::hotkey::register_hotkey(
                            hooks::hotkey::HotkeySlotId::Screenshot,
                            &startup_hotkey,
                        ) {
                            Ok(_) => return,
                            Err(e) if e == "热键线程未就绪" => {
                                std::thread::sleep(std::time::Duration::from_millis(50));
                                continue;
                            }
                            Err(e) => {
                                crate::utils::logger::log(
                                    "hotkey",
                                    &format!("启动注册热键失败: {}", e),
                                );
                                return;
                            }
                        }
                    }
                    crate::utils::logger::log("hotkey", "启动时注册热键超时（热键线程未就绪）");
                });
            }

            // 启动时按配置注册录屏热键（禁用时不注册，理由同截图）
            let startup_recording_hotkey = startup_config.recording_hotkey;
            if startup_config.recording_enabled && !startup_recording_hotkey.is_empty() {
                std::thread::spawn(move || {
                    for _ in 0..40 {
                        match hooks::hotkey::register_hotkey(
                            hooks::hotkey::HotkeySlotId::Recording,
                            &startup_recording_hotkey,
                        ) {
                            Ok(_) => return,
                            Err(e) if e == "热键线程未就绪" => {
                                std::thread::sleep(std::time::Duration::from_millis(50));
                                continue;
                            }
                            Err(e) => {
                                crate::utils::logger::log(
                                    "hotkey",
                                    &format!("启动注册录屏热键失败: {}", e),
                                );
                                return;
                            }
                        }
                    }
                    crate::utils::logger::log("hotkey", "启动时注册录屏热键超时（热键线程未就绪）");
                });
            }

            // 将浮球（orb）窗口定位：优先恢复上次拖拽后的记忆位置，
            // 未记忆时回退到主屏右下角（覆盖 tauri.conf.json 默认的左上角 (100, 100)）
            if let Some(orb) = app.get_webview_window("orb") {
                // inner_size() 已返回物理像素，与物理坐标的 workarea 单位一致
                let inner = orb.inner_size().unwrap_or_default();
                let win_w = inner.width as i32;
                let win_h = inner.height as i32;
                let scale = orb.scale_factor().unwrap_or(1.0);
                let visual_size = 56.0 * scale;
                // Legacy orb: 42px in a 64px window (11px margin); new orb: 56px in 96px (20px margin).
                // The 9px difference keeps the old visual anchor stable during migration.
                let position_offset = (9.0 * scale).round() as i32;
                let saved = app
                    .state::<config::ConfigManager>()
                    .get_window_position("orb")
                    .ok()
                    .flatten();
                if let Some(pos) = saved {
                    // 裁剪到显示器工作区，防止分辨率/显示器布局变化后 orb 跑到屏幕外
                    let (x, y) = commands::clamp_position_to_workarea(
                        pos.x - position_offset,
                        pos.y - position_offset,
                        win_w,
                        win_h,
                    );
                    let _ = orb.set_position(tauri::Position::Physical(
                        tauri::PhysicalPosition::new(x, y),
                    ));
                    // Normalize legacy/window coordinates to the visual-anchor format used by the frontend.
                    let _ = app.state::<config::ConfigManager>().set_window_position(
                        "orb",
                        config::WindowPosition {
                            x: x + position_offset,
                            y: y + position_offset,
                        },
                    );
                } else {
                    let margin = 20.0f64;
                    // 取主屏工作区（已排除任务栏），避免浮球被任务栏遮挡
                    // SPI_GETWORKAREA 在 DPI-aware 进程下返回物理像素，与 PhysicalPosition 单位一致
                    #[cfg(target_os = "windows")]
                    {
                        use windows::Win32::Foundation::RECT;
                        use windows::Win32::UI::WindowsAndMessaging::{
                            SystemParametersInfoW, SPI_GETWORKAREA,
                            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
                        };
                        let mut rc = RECT::default();
                        let ok = unsafe {
                            SystemParametersInfoW(
                                SPI_GETWORKAREA,
                                0,
                                Some(&mut rc as *mut _ as *mut std::ffi::c_void),
                                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                            )
                            .is_ok()
                        };
                        if ok {
                            let x = rc.right as f64 - (win_w as f64 + visual_size) / 2.0 - margin;
                            let y = rc.bottom as f64 - (win_h as f64 + visual_size) / 2.0 - margin;
                            let _ = orb.set_position(tauri::Position::Physical(
                                tauri::PhysicalPosition::new(x as i32, y as i32),
                            ));
                        }
                    }
                }
            }

            // 注：不再在 Rust 端预创建 screenshot-overlay 窗口。
            // dev 模式下 Rust 端创建窗口时 app URL 尚未初始化，
            // WebviewUrl::App("index.html") 会被解析为 about:blank，
            // 导致前端代码无法加载、BitBlt 截屏失败。
            // 改为让前端 ensureScreenshotWindow() 自行创建窗口。

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_selection,
            commands::copy_text,
            commands::clipboard_read_text,
            commands::copy_selection,
            commands::get_toolbar_position,
            commands::show_toolbar,
            commands::hide_toolbar,
            commands::show_orb,
            commands::hide_orb,
            commands::toggle_orb,
            commands::harden_webview_window,
            commands::write_client_log,
            commands::show_palette,
            commands::hide_palette,
            commands::get_scroll_navigation_state,
            commands::set_scroll_navigation_percent,
            commands::recapture_scroll_target,
            commands::navigate_scroll,
            commands::start_utility_hub,
            commands::show_utility_hub,
            commands::stop_utility_color_pick,
            commands::hide_utility_hub,
            commands::get_utility_hub_enabled,
            commands::set_utility_hub_enabled,
            commands::show_file_shelf,
            commands::hide_file_shelf,
            commands::get_file_shelf_enabled,
            commands::set_file_shelf_enabled,
            commands::shelf_list,
            commands::shelf_add_paths,
            commands::shelf_add_png,
            commands::shelf_begin_drag,
            commands::shelf_remove,
            commands::shelf_reorder,
            commands::shelf_clear,
            commands::shelf_set_collapsed,
            commands::shelf_reveal,
            commands::shelf_open,
            commands::shelf_paste,
            commands::shelf_thumbnail,
            commands::start_utility_color_pick,
            commands::show_sketch_window,
            commands::hide_sketch_window,
            commands::get_sketch_enabled,
            commands::set_sketch_enabled,
            commands::capture_sketch_background,
            commands::start_screenshot,
            commands::mark_screenshot_overlay_heartbeat,
            commands::is_capture_session_active,
            commands::show_screenshot_error,
            commands::consume_screenshot_start_pending,
            commands::consume_recording_select_start_pending,
            commands::consume_sketch_start_pending,
            commands::consume_todo_quick_add_pending,
            commands::mark_orb_ready,
            commands::cancel_screenshot,
            commands::selector_prepare,
            commands::selector_begin,
            commands::selector_end,
            commands::selector_dispose,
            commands::get_virtual_desktop_bounds,
            commands::get_screenshot_monitor_bounds,
            commands::get_screen_cache_png,
            commands::capture_region,
            commands::start_long_capture,
            commands::stop_long_capture,
            commands::cancel_long_capture,
            commands::reposition_long_capture_controls,
            commands::get_long_capture_status,
            commands::get_long_capture_preview,
            commands::save_long_capture,
            commands::clipboard_set_long_capture,
            commands::discard_long_capture,
            commands::clipboard_set_image,
            commands::ocr_region,
            commands::pin_image,
            commands::close_pin,
            commands::pin_context_menu_action,
            commands::show_settings,
            commands::show_tool_config,
            commands::exit_app,
            commands::restart_app,
            commands::call_ai,
            commands::call_ai_stream,
            commands::cancel_ai_stream,
            updater::get_update_status,
            updater::check_for_updates,
            updater::dismiss_update,
            updater::install_update,
            commands::get_ai_config,
            commands::update_ai_config,
            commands::get_config_storage_notice,
            commands::get_theme_preferences,
            commands::set_theme_preferences,
            commands::set_orb_icon,
            commands::replace_selection,
            commands::get_auto_start,
            commands::set_auto_start,
            commands::open_url,
            commands::save_image,
            commands::set_qrcode_preview,
            commands::clamp_window_to_workarea,
            commands::get_screenshot_hotkey,
            commands::set_screenshot_hotkey,
            commands::check_hotkey_conflicts,
            commands::get_sketch_hotkey,
            commands::set_sketch_hotkey,
            commands::set_screenshot_enabled,
            commands::get_screenshot_enabled,
            commands::set_text_toolbar_enabled,
            commands::get_text_toolbar_enabled,
            commands::get_toolbar_features,
            commands::set_toolbar_features,
            commands::get_toolbar_feature_order,
            commands::set_toolbar_feature_order,
            commands::get_search_engine,
            commands::set_search_engine,
            commands::get_dedup_mode,
            commands::set_dedup_mode,
            commands::get_md5_length,
            commands::set_md5_length,
            commands::get_numbering_style,
            commands::set_numbering_style,
            commands::get_clear_options,
            commands::set_clear_options,
            commands::tts_speak,
            commands::tts_stop,
            commands::tts_pause,
            commands::tts_resume,
            commands::tts_get_voices,
            commands::tts_get_state,
            commands::tts_get_progress,
            commands::get_tts_config,
            commands::set_tts_config,
            commands::show_monitor_window,
            commands::show_system_cleaner_window,
            commands::hide_system_cleaner_window,
            commands::get_system_cleaner_enabled,
            commands::set_system_cleaner_enabled,
            commands::disk_cleanup_rules,
            commands::disk_cleanup_status,
            commands::disk_cleanup_volumes,
            commands::disk_cleanup_scan,
            commands::disk_cleanup_start,
            commands::disk_cleanup_cancel,
            commands::disk_cleanup_discover_start,
            commands::disk_cleanup_discover_cancel,
            commands::disk_cleanup_discover_status,
            commands::disk_cleanup_watch_status,
            commands::disk_cleanup_watch_update,
            commands::disk_cleanup_watch_add_directory,
            commands::disk_cleanup_watch_remove_directory,
            commands::disk_cleanup_watch_run_now,
            commands::disk_cleanup_audit_list,
            commands::disk_cleanup_audit_read,
            commands::disk_cleanup_audit_clear,
            commands::disk_cleanup_audit_export,
            commands::disk_cleanup_pick_directory,
            commands::disk_cleanup_quarantine_discovery,
            commands::disk_cleanup_forget_discovery,
            commands::disk_cleanup_quarantine_list,
            commands::disk_cleanup_quarantine_summary,
            commands::disk_cleanup_quarantine_restore,
            commands::disk_cleanup_quarantine_purge,
            commands::disk_cleanup_quarantine_purge_all,
            commands::get_system_cleaner_quarantine_days,
            commands::set_system_cleaner_quarantine_days,
            commands::hide_monitor_window,
            commands::set_window_position,
            commands::reset_window_position,
            commands::get_system_monitor_enabled,
            commands::set_system_monitor_enabled,
            commands::get_system_monitor_config,
            commands::set_system_monitor_config,
            commands::get_pomodoro_state,
            commands::start_pomodoro,
            commands::start_pomodoro_for_todo,
            commands::pause_pomodoro,
            commands::reset_pomodoro,
            commands::skip_pomodoro,
            commands::get_pomodoro_config,
            commands::set_pomodoro_config,
            commands::show_timer_window,
            commands::hide_timer_window,
            commands::get_timer_enabled,
            commands::set_timer_enabled,
            commands::get_timer_reminders_enabled,
            commands::set_timer_reminders_enabled,
            commands::get_timer_reminder_sound,
            commands::set_timer_reminder_sound,
            commands::get_timer_lunar_enabled,
            commands::set_timer_lunar_enabled,
            commands::get_timers,
            commands::get_timer_storage_notice,
            commands::create_timer,
            commands::delete_timer,
            commands::set_timer_duration,
            commands::rename_timer,
            commands::add_timer_lap,
            commands::start_timer,
            commands::pause_timer,
            commands::reset_timer,
            commands::add_timer_seconds,
            commands::get_todos,
            commands::get_deleted_todos,
            commands::get_todo_storage_notice,
            commands::purge_deleted_todos,
            commands::export_todos,
            commands::import_todos,
            commands::apply_todo_import,
            commands::reorder_todos,
            commands::move_todo,
            commands::get_todo_lists,
            commands::create_todo_list,
            commands::update_todo_list,
            commands::delete_todo_list,
            commands::create_todo,
            commands::update_todo,
            commands::set_todo_completed,
            commands::snooze_todo,
            commands::delete_todo,
            commands::restore_todo,
            commands::get_todo_enabled,
            commands::get_todo_quick_add_hotkey,
            commands::set_todo_quick_add_hotkey,
            commands::get_todo_reminders_enabled,
            commands::set_todo_reminders_enabled,
            commands::get_todo_reminder_sound,
            commands::set_todo_reminder_sound,
            commands::set_todo_enabled,
            commands::show_todo_window,
            commands::hide_todo_window,
            commands::get_sticky_notes_enabled,
            commands::set_sticky_notes_enabled,
            commands::get_sticky_notes,
            commands::get_sticky_storage_notice,
            commands::get_sticky_note,
            commands::create_sticky_note,
            commands::update_sticky_note_content,
            commands::update_sticky_note_color,
            commands::set_sticky_note_position,
            commands::set_sticky_note_size,
            commands::reset_sticky_note_size,
            commands::show_sticky_note,
            commands::collect_sticky_note,
            commands::collect_all_notes,
            commands::show_all_notes,
            commands::delete_sticky_note,
            commands::save_sticky_note_image,
            commands::import_sticky_note_image,
            commands::copy_sticky_note_image,
            commands::delete_sticky_note_image,
            commands::get_sticky_note_images_dir,
            commands::restore_pinned_notes,
            commands::show_sticky_notes_manager,
            commands::hide_sticky_notes_manager,
            commands::start_recording_select,
            commands::start_recording,
            commands::show_recording_controls,
            commands::show_recording_indicator,
            commands::finish_recording_controls,
            commands::pause_recording,
            commands::resume_recording,
            commands::stop_recording,
            commands::cancel_recording,
            commands::cancel_recording_and_select,
            commands::cancel_recording_select,
            commands::get_recording_state,
            commands::is_recording_select_active,
            commands::clipboard_set_gif,
            commands::save_gif,
            commands::save_video_file,
            commands::enumerate_windows,
            commands::detect_screenshot_target,
            commands::capture_region_live,
            commands::set_smart_screenshot_mode,
            commands::set_smart_screenshot_controls_bounds,
            commands::set_screenshot_text_editing,
            commands::get_recording_enabled,
            commands::set_recording_enabled,
            commands::get_recording_hotkey,
            commands::set_recording_hotkey,
            commands::get_recording_config,
            commands::set_recording_config,
            commands::get_recording_save_path,
            commands::set_recording_save_path,
            commands::get_screenshot_save_path,
            commands::set_screenshot_save_path,
            commands::get_pin_border_color,
            commands::set_pin_border_color,
            commands::get_pin_border_width,
            commands::set_pin_border_width,
            commands::pick_folder,
            commands::get_tools_autostart,
            commands::set_tools_autostart,
            commands::get_quick_input_enabled,
            commands::get_quick_input_state,
            commands::set_quick_input_enabled,
            commands::get_quick_input_trigger_key,
            commands::set_quick_input_trigger_key,
            commands::get_quick_input_mode,
            commands::set_quick_input_mode,
            commands::get_quick_input_history_limit,
            commands::set_quick_input_history_limit,
            commands::get_quick_input_history_enabled,
            commands::set_quick_input_history_enabled,
            commands::set_quick_input_highlight,
            commands::confirm_quick_input_hold,
            commands::set_quick_input_wheel_parents,
            commands::back_quick_input_wheel,
            commands::get_quick_input_snippets,
            commands::set_quick_input_snippets,
            commands::get_quick_input_snippets_enabled,
            commands::set_quick_input_snippets_enabled,
            commands::get_quick_input_sound_enabled,
            commands::set_quick_input_sound_enabled,
            commands::get_quick_input_sound_style,
            commands::set_quick_input_sound_style,
            commands::get_quick_input_sound_volume,
            commands::set_quick_input_sound_volume,
            commands::preview_quick_input_sound,
            commands::get_quick_input_history,
            commands::get_quick_input_history_notice,
            commands::clear_quick_input_history,
            commands::remove_quick_input_history_item,
            commands::set_quick_input_history_favorite,
            commands::quick_input_paste,
            commands::ensure_quick_input_window,
            commands::toggle_quick_input_wheel,
            commands::cancel_quick_input_wheel,
            commands::start_window_pin_pick,
            commands::stop_window_pin_pick,
            commands::get_pinned_windows,
            commands::unpin_window,
            commands::unpin_all_windows,
        ])
        // 用 `.build(..).run(callback)` 而不是裸 `.run(..)`：这里要挂一层**退出兜底**。
        //
        // `SetSystemCursor` 改的是**系统级**箭头，还原句柄是本进程 `CopyIcon` 出来的副本 ——
        // 进程一没就再也还不了，用户会一直看到取色笔 / 准星直到重启。目前显式收尾点有三处
        // （托盘 quit、`exit_app`、更新安装），但每新增一条退出路径都会**静默**漏掉它
        // （更新安装就是这么漏的）。这层兜底让"优雅退出"这一整类路径自动覆盖。
        //
        // ⚠️ 它兜不住**非优雅**退出：崩溃、被任务管理器结束，以及更新插件内部的
        // `std::process::exit(0)`（那条只能在 `updater::install_update` 里显式收尾）。
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app_handle, event| match event {
            tauri::RunEvent::ExitRequested { .. } => {
                crate::utils::logger::log("lifecycle", "exit requested");
            }
            tauri::RunEvent::Exit => {
                // 退出日志是「到底退没退」的唯一事后证据：没有它，残留进程/多实例
                // 只能靠 tasklist 现场判断。
                crate::utils::logger::log("lifecycle", "exit");
                // 退出时取消正在跑的清理任务：半途被杀会留下「删了一半」的目录树
                if let Some(state) = _app_handle.try_state::<disk_cleanup::CleanState>() {
                    state.request_cancel();
                }
                crate::hooks::mouse::stop_color_pick();
                crate::hooks::mouse::stop_window_pin();
                crate::window_pin::cleanup();
                // 录屏成片在保存后仍会留在 %TEMP% 供预览播放，退出时一并清掉
                crate::recording::cleanup_temp_files();
            }
            _ => {}
        });
}
