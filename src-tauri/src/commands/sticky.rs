use super::*;
use crate::sticky_note::lock_show_txn;
use tauri::Emitter;

#[tauri::command]
pub fn get_sticky_notes_enabled(config_manager: State<'_, ConfigManager>) -> Result<bool, String> {
    config_manager.get_sticky_notes_enabled()
}

#[tauri::command]
pub async fn set_sticky_notes_enabled(
    enabled: bool,
    app: tauri::AppHandle,
    config_manager: State<'_, ConfigManager>,
) -> Result<(), String> {
    // 整个启用 / 禁用事务都在锁内：禁用写 enabled=false 与恢复读 enabled 必须串行，
    // 否则恢复可能在禁用完成之后仍按旧值重建窗口。
    let mut show_seq = 0u64;
    if enabled {
        // 重新启用属于「显示类」请求：先预留事件序号（锁内才登记到实际便签上），
        // 避免排队中的 Alt+F4 关闭任务随后把刚恢复的窗口又隐藏掉。
        show_seq = crate::sticky_note::reserve_note_show_seq();
    }
    let _txn = lock_show_txn();
    if !enabled {
        // 关闭工具：隐藏管理窗，销毁所有便签窗（数据与 visible 保留，重新启用时恢复）
        if let Some(manager) = app.get_webview_window("sticky-notes-manager") {
            let _ = manager.hide();
        }
        if let Some(store) = app.try_state::<crate::sticky_note::NoteStore>() {
            if let Ok(notes) = store.list() {
                for note in notes {
                    if let Err(error) = crate::sticky_note::destroy_note_window(&app, &note.id) {
                        // 销毁失败降级隐藏：禁用后不能残留可见的便签窗
                        if let Err(hide_error) = crate::sticky_note::hide_note_window(&app, &note.id)
                        {
                            crate::utils::logger::log(
                                "sticky_note",
                                &format!(
                                    "禁用便利贴时销毁 {} 的窗口失败（{}）且降级隐藏也失败: {}",
                                    note.id, error, hide_error
                                ),
                            );
                        } else {
                            crate::utils::logger::log(
                                "sticky_note",
                                &format!(
                                    "禁用便利贴时销毁 {} 的窗口失败（{}），已降级隐藏",
                                    note.id, error
                                ),
                            );
                        }
                    }
                }
            }
        }
        return config_manager.update_sticky_notes_enabled(false);
    }

    // 启用分支：本函数已持事务锁并确认处于启用态。
    //
    // ① 先落配置再恢复：`restore_pinned_notes_inner` 自己不再检查 enabled，调用方负责
    //    在此之前把配置写成 true。
    // ② 必须把「数据里 visible=true」的便签重新贴回桌面。缺这一步的后果是：桌面空无一物，
    //    而管理窗仍写「桌面 N 张」、`hiddenCount=0` 让「唤出全部」置灰 —— 用户只能重启，
    //    或逐张点两次眼睛（先收起再唤出）。这是「禁用→再启用」路径上的空白。
    config_manager.update_sticky_notes_enabled(true)?;
    if let Some(store) = app.try_state::<crate::sticky_note::NoteStore>() {
        match restore_pinned_notes_inner(&app, &store, false, show_seq) {
            Ok(result) => crate::utils::logger::log(
                "sticky_note",
                &format!(
                    "重新启用便利贴：恢复 {} 张已钉便签（{} 张失败）",
                    result.shown,
                    result.failed.len()
                ),
            ),
            Err(error) => crate::utils::logger::log(
                "sticky_note",
                &format!("重新启用便利贴恢复失败: {error}"),
            ),
        }
    }
    Ok(())
}

#[tauri::command]
pub fn get_sticky_notes(
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<Vec<crate::sticky_note::StickyNote>, String> {
    store.list()
}

/// 启动时的存储提示。`readonly` 区分两件事，管理窗必须分开处理：
/// - `true`：读取失败、本次运行**不能保存** → 显示「读取失败」，而不是「还没有便利贴」；
/// - `false`：只是提示（如内容损坏已备份、本次从空列表开始）→ 正常显示列表/空状态，
///   提示作为普通信息展示；当成错误会让用户以为数据没读出来，且重试永远无效。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StickyStorageNotice {
    pub message: String,
    pub readonly: bool,
}

/// 批量唤出 / 恢复的结果：实际成功的张数 + 建窗失败的便签 id。
///
/// 单张建窗失败不会让整个命令报错（否则排在其后的便签全都出不来），但也不能只写日志：
/// 旧版只返回 `usize`，前端拿不到失败信息，只能把「只出来一部分」当成全部成功。
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkShowResult {
    pub shown: usize,
    /// 本次确认已显示在桌面上的便签 id（含并发调用已显示的）
    pub shown_ids: Vec<String>,
    pub failed: Vec<String>,
    /// `failed` 中最终没有被回滚为 visible=false 的便签 id（回滚写盘失败，或调用方
    /// 根本没要求回滚）。它们数据上仍是 visible=true：前端不能因为列表里显示
    /// 「已贴在桌面」就自动撤掉警告。
    pub rollback_failed: Vec<String>,
}

/// 该便签此刻是否有可见窗口：回滚 visible=false 之前用它排除「并发唤出已成功」的情形。
/// `is_visible` 查询失败按「可见」处理，避免一次瞬时查询错误误删刚显示的窗口 / 误回滚。
fn note_window_visible(app: &tauri::AppHandle, id: &str) -> bool {
    match app.get_webview_window(&crate::sticky_note::note_window_label(id)) {
        Some(win) => match win.is_visible() {
            Ok(visible) => visible,
            Err(error) => {
                crate::utils::logger::log(
                    "sticky_note",
                    &format!("查询便签 {id} 窗口可见性失败（按可见处理）: {error}"),
                );
                true
            }
        },
        None => false,
    }
}

#[tauri::command]
pub fn get_sticky_storage_notice(
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Option<StickyStorageNotice> {
    store
        .load_issue()
        .map(|(message, readonly)| StickyStorageNotice { message, readonly })
}

#[tauri::command]
pub fn get_sticky_note(
    id: String,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<crate::sticky_note::StickyNote, String> {
    store.get(&id)
}

/// 新建一张便签并立即在桌面显示聚焦（方便直接输入）。
///
/// # 必须保持 `async`
///
/// 本命令经 `show_note_window` 调用 `WebviewWindowBuilder::build()` 创建窗口。
/// Tauri 在 Windows 上禁止在**同步**命令里建窗：非 async 命令在主线程上 inline
/// 执行，而主线程此刻正处在 WebView2 的 IPC 回调内部，`build()` 所需的主线程
/// 再次调度永远无法执行，整个应用会死锁冻结。
/// 参见 https://docs.rs/tauri/latest/tauri/webview/struct.WebviewWindowBuilder.html
/// 的 Known issues（"On Windows, this function deadlocks when used in a synchronous
/// command..."）。改回 `pub fn` 会重现「新建便利贴后应用卡死」。
#[tauri::command]
pub async fn create_sticky_note(
    app: tauri::AppHandle,
    color_id: Option<String>,
    x: Option<i32>,
    y: Option<i32>,
    store: State<'_, crate::sticky_note::NoteStore>,
    config_manager: State<'_, ConfigManager>,
) -> Result<crate::sticky_note::StickyNote, String> {
    let _txn = lock_show_txn();
    // 禁用工具与新建并发时：禁用先拿到锁并写完 enabled=false 后，这里不能再建出新窗口
    if !config_manager.get_sticky_notes_enabled()? {
        return Err("便利贴工具已禁用".to_string());
    }
    let (dx, dy) = default_sticky_note_position(store.list()?.len());
    let color = color_id.unwrap_or_else(|| crate::sticky_note::DEFAULT_COLOR_ID.to_string());
    let note = store.create(&color, x.unwrap_or(dx), y.unwrap_or(dy))?;
    if let Err(error) = crate::sticky_note::show_note_window(&app, &note, true) {
        // 并发唤出 / 恢复可能已经把这扇窗显示出来：算新建成功，不能回滚。
        if note_window_visible(&app, &note.id) {
            notify_sticky_notes_changed(&app);
            return Ok(note);
        }
        // 新建失败就把这条刚创建的记录删掉：保留成「已收起的空白便签」会让用户每次
        // 重试都多出一条重复空便签。删除也失败（写盘坏了）才退回标记为已收起。
        if let Err(delete_error) = store.delete(&note.id) {
            crate::utils::logger::log(
                "sticky_note",
                &format!("新建便签 {} 失败后清理记录失败: {}", note.id, delete_error),
            );
            if let Err(rollback_error) = store.revert_visibility(&note.id, false) {
                crate::utils::logger::log(
                    "sticky_note",
                    &format!(
                        "新建便签 {} 失败后回滚 visible=false 失败: {}",
                        note.id, rollback_error
                    ),
                );
            }
        }
        notify_sticky_notes_changed(&app);
        return Err(error);
    }
    notify_sticky_notes_changed(&app);
    Ok(note)
}

#[tauri::command]
pub fn update_sticky_note_content(
    app: tauri::AppHandle,
    id: String,
    content: String,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<crate::sticky_note::StickyNote, String> {
    let note = store.update_content(&id, &content)?;
    notify_sticky_notes_changed(&app);
    Ok(note)
}

#[tauri::command]
pub fn update_sticky_note_color(
    app: tauri::AppHandle,
    id: String,
    color_id: String,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<crate::sticky_note::StickyNote, String> {
    let note = store.update_color(&id, &color_id)?;
    notify_sticky_notes_changed(&app);
    Ok(note)
}

/// 记住用户手动拖出来的窗口尺寸（逻辑像素，含透明留白）。
/// 写入后便签进入「手动尺寸」模式：前端不再按内容下发高度。
///
/// 不下发列表刷新事件（与 `set_sticky_note_position` 同理）：拖拽过程中会被防抖地多次调用，
/// 而管理窗并不展示尺寸，多广播一次就是一次无谓的整列表重渲染。
#[tauri::command]
pub fn set_sticky_note_size(
    id: String,
    width: f64,
    height: f64,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<crate::sticky_note::StickyNote, String> {
    store.set_size(&id, width, height)
}

/// 恢复「宽度固定 + 高度随内容」的自动尺寸（双击右下角手柄时调用）。
#[tauri::command]
pub fn reset_sticky_note_size(
    id: String,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<crate::sticky_note::StickyNote, String> {
    store.reset_size(&id)
}

/// 拖拽过程中回写窗口位置（物理像素）。调用频繁，不触发列表刷新事件。
///
/// ⚠️ 本命令是便利贴位置的落盘入口，必须与窗口位置记忆**共用同一份抑制判据**
/// （`position_save_is_suppressed`）：
/// 便签贴屏幕下沿时，内容变高（或用户往下拖大）会让 `clamp_window_to_workarea` 把窗口
/// 挤回工作区；那次程序性移动同样触发前端的 `onMoved`，而前端会在 250ms 后回写位置。
/// 抑制的键是**窗口 label**（`sticky-note-<id>`），本命令拿的是 note id —— 所以这里必须
/// 自己换算；漏了这一步，抑制对便签就是死代码，"被挤过的 y" 会被永久记进 notes.json，
/// 内容缩回后也不回落（表现为便签反复编辑后自己往上爬）。
#[tauri::command]
pub fn set_sticky_note_position(
    id: String,
    x: i32,
    y: i32,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<(), String> {
    if position_save_is_suppressed(&crate::sticky_note::note_window_label(&id)) {
        return Ok(());
    }
    store.update_position(&id, x, y)?;
    Ok(())
}

/// 唤出某张（可能已收起）便签：标记 visible=true 并重建/聚焦窗口。
///
/// 必须保持 `async`：会经 `show_note_window` → `WebviewWindowBuilder::build()` 建窗，
/// 与 `create_sticky_note` 同理，同步命令在 Windows 上会死锁。
#[tauri::command]
pub async fn show_sticky_note(
    app: tauri::AppHandle,
    id: String,
    store: State<'_, crate::sticky_note::NoteStore>,
    config_manager: State<'_, ConfigManager>,
) -> Result<crate::sticky_note::StickyNote, String> {
    // 工具已禁用时直接拒绝：失败的显示请求不能推进序号、取消排队的关闭任务
    if !config_manager.get_sticky_notes_enabled()? {
        return Err("便利贴工具已禁用".to_string());
    }
    // 先确认便签存在再预留序号
    if let Err(error) = store.get(&id) {
        return Err(error);
    }
    // 只预留序号（与关闭请求比先后），拿到锁并确认存在后再登记
    let show_seq = crate::sticky_note::reserve_note_show_seq();
    let _txn = lock_show_txn();
    // 锁内复检：与禁用事务串行
    if !config_manager.get_sticky_notes_enabled()? {
        return Err("便利贴工具已禁用".to_string());
    }
    let existing = store.get(&id)?;
    // 等锁期间用户按了 Alt+F4（关闭请求更晚）：以关闭为准，本次唤出未执行；
    // 返回 Ok 不当作失败（用户自己刚关闭了它，报「唤出失败」是误报）。
    if crate::sticky_note::note_close_requested_after(&id, show_seq) {
        return Ok(existing);
    }
    crate::sticky_note::record_note_show_seq(std::slice::from_ref(&id), show_seq);
    let was_visible = existing.visible;
    // 已可见的便签只聚焦 / 重建窗口，不重复写 visible（否则每次点行都刷新 updated_at）；
    // 从隐藏改为显示也不刷新 updated_at（mark_visible），失败回滚不会改动时间戳。
    let note = if was_visible {
        existing
    } else {
        match store.mark_visible(&id) {
            Ok(note) => note,
            Err(error) => {
                crate::sticky_note::forget_note_show_seq(&id);
                return Err(error);
            }
        }
    };
    if let Err(error) = crate::sticky_note::show_note_window(&app, &note, true) {
        // 并发唤出可能已经把窗口建好并显示：不能再回滚成「已收起」，也不该报失败。
        if note_window_visible(&app, &id) {
            notify_sticky_notes_changed(&app);
            return Ok(note);
        }
        // 建窗/显示失败且此刻没有可见窗口：无论原本 visible 是什么，回滚成 false 才是
        // 真实状态（原本 visible=true 也可能是之前启动恢复失败 / 回滚失败留下的幽灵记录，
        // 不回滚它就会一直显示「已贴在桌面」却没有可打开的窗口）。
        if let Err(rollback_error) = store.revert_visibility(&id, false) {
            crate::utils::logger::log(
                "sticky_note",
                &format!("唤出便签 {id} 失败后回滚 visible=false 失败: {rollback_error}"),
            );
        }
        // 回滚成功时数据已从 visible=true 变回 false，必须广播让监听方同步
        notify_sticky_notes_changed(&app);
        return Err(error);
    }
    if !was_visible {
        notify_sticky_notes_changed(&app);
    }
    Ok(note)
}

/// 收起某张便签：标记 visible=false 并销毁窗口。
///
/// 正文由前端在调用本命令前通过 `update_sticky_note_content` 落盘（收起按钮 / Esc 会先
/// blur 并冲盘，等锁期间的新输入也走同一保存通道）。正文不再随本命令传入：命令可能因
/// 等事务锁而挂起，点击那一刻的旧快照会覆盖期间写入的新正文。
#[tauri::command]
pub async fn collect_sticky_note(
    app: tauri::AppHandle,
    id: String,
    store: State<'_, crate::sticky_note::NoteStore>,
    config_manager: State<'_, ConfigManager>,
) -> Result<crate::sticky_note::StickyNote, String> {
    // 保持 async 以便在工作线程上等事务锁：同步命令在主线程 inline 执行，等锁会与
    // 持锁异步命令里的窗口查询（需主线程应答）互等。
    let _txn = lock_show_txn();
    // 工具已禁用：窗口由禁用分支负责销毁，这里不能改写 visible（禁用保留 visible 供
    // 重新启用恢复）
    if !config_manager.get_sticky_notes_enabled()? {
        return Err("便利贴工具已禁用".to_string());
    }
    let note = store.set_visible(&id, false)?;
    if let Err(error) = crate::sticky_note::destroy_note_window(&app, &id) {
        // 销毁失败先降级为隐藏：数据已是 visible=false，窗口仍须不可见；隐藏也失败才回滚
        // visible=true 保持一致（回滚失败的极端双重故障只能记日志，等用户重试）。
        match crate::sticky_note::hide_note_window(&app, &id) {
            Ok(()) => {
                crate::utils::logger::log(
                    "sticky_note",
                    &format!("收起便签 {id} 销毁窗口失败（{error}），已降级隐藏"),
                );
                // 窗口只是隐藏、页面仍存活：通知前端复位收起中状态，重新唤出后可继续编辑
                let label = crate::sticky_note::note_window_label(&id);
                let _ = app.emit_to(label.as_str(), "sticky-note-still-alive", "collected");
            }
            Err(hide_error) => {
                crate::utils::logger::log(
                    "sticky_note",
                    &format!(
                        "收起便签 {id} 销毁窗口失败（{error}）且降级隐藏也失败: {hide_error}"
                    ),
                );
                if let Err(rollback_error) = store.revert_visibility(&id, true) {
                    crate::utils::logger::log(
                        "sticky_note",
                        &format!("收起便签 {id} 后回滚 visible=true 也失败: {rollback_error}"),
                    );
                }
                notify_sticky_notes_changed(&app);
                return Err(error);
            }
        }
    }
    notify_sticky_notes_changed(&app);
    Ok(note)
}

/// 一键收起所有已钉在桌面的便签。
#[tauri::command]
pub async fn collect_all_notes(
    app: tauri::AppHandle,
    store: State<'_, crate::sticky_note::NoteStore>,
    config_manager: State<'_, ConfigManager>,
) -> Result<(), String> {
    let _txn = lock_show_txn();
    if !config_manager.get_sticky_notes_enabled()? {
        return Err("便利贴工具已禁用".to_string());
    }
    let notes = store.list()?;
    for note in notes {
        if !note.visible {
            // 幽灵残留：数据已收起但窗口仍在桌面（之前收起时销毁/隐藏与回滚都失败）。
            // 这里补做销毁/隐藏，不改写 visible。
            if note_window_visible(&app, &note.id) {
                if let Err(error) = crate::sticky_note::destroy_note_window(&app, &note.id) {
                    if let Err(hide_error) = crate::sticky_note::hide_note_window(&app, &note.id) {
                        crate::utils::logger::log(
                            "sticky_note",
                            &format!(
                                "收起全部时清理残留便签窗 {} 失败（{} / {}）",
                                note.id, error, hide_error
                            ),
                        );
                    }
                }
            }
            continue;
        }
        if note.visible {
            if let Err(error) = store.set_visible(&note.id, false) {
                // 前面几张已经收起并销毁了窗口：返回前也要广播，别让监听方停在旧列表
                notify_sticky_notes_changed(&app);
                return Err(error);
            }
            if let Err(error) = crate::sticky_note::destroy_note_window(&app, &note.id) {
                // 销毁失败先降级隐藏；隐藏也失败才回滚这一张的 visible=true 保持一致
                match crate::sticky_note::hide_note_window(&app, &note.id) {
                    Ok(()) => {
                        crate::utils::logger::log(
                            "sticky_note",
                            &format!(
                                "收起便签 {} 销毁窗口失败（{}），已降级隐藏",
                                note.id, error
                            ),
                        );
                        let label = crate::sticky_note::note_window_label(&note.id);
                        let _ = app.emit_to(label.as_str(), "sticky-note-still-alive", "collected");
                    }
                    Err(hide_error) => {
                        crate::utils::logger::log(
                            "sticky_note",
                            &format!(
                                "收起便签 {} 销毁窗口失败（{}）且降级隐藏也失败: {}",
                                note.id, error, hide_error
                            ),
                        );
                        if let Err(rollback_error) = store.revert_visibility(&note.id, true) {
                            crate::utils::logger::log(
                                "sticky_note",
                                &format!(
                                    "收起便签 {} 后回滚 visible=true 也失败: {}",
                                    note.id, rollback_error
                                ),
                            );
                        }
                        notify_sticky_notes_changed(&app);
                        return Err(error);
                    }
                }
            }
        }
    }
    notify_sticky_notes_changed(&app);
    Ok(())
}

/// 一键把所有「已收起」的便签重新贴回桌面（`collect_all_notes` 的逆操作）。
///
/// # 必须保持 `async`
///
/// 循环里每张便签都会经 `show_note_window` 触发 `WebviewWindowBuilder::build()` 建窗，
/// 与 `restore_pinned_notes` 完全同理：Windows 上同步命令在主线程 inline 执行会死锁整个
/// 应用。已有守卫 `window_building_commands_stay_async` 钉住这一点。
///
/// 返回成功张数与建窗失败的便签 id。**建窗**失败不中断后续（同 `restore_pinned_notes`）——
/// 并发下个别窗口会因竞态建不出来，用 `?` 直接上抛会让排在它后面的便签全都出不来。
/// 失败项会把 visible 回滚为 false：否则列表/摘要仍把它算作「已贴在桌面」，
/// 用户既看不到窗口，也失去了直接重试的入口（「唤出全部」按钮会因 hiddenCount=0 置灰）。
/// 落盘失败（`set_visible`）仍然上抛：那说明整个 notes.json 写不进去，继续跑也是白跑。
#[tauri::command]
pub async fn show_all_notes(
    app: tauri::AppHandle,
    store: State<'_, crate::sticky_note::NoteStore>,
    config_manager: State<'_, ConfigManager>,
) -> Result<BulkShowResult, String> {
    // 工具已禁用时直接返回：不登记显示序号、也不建窗
    if !config_manager.get_sticky_notes_enabled()? {
        return Err("便利贴工具已禁用".to_string());
    }
    let show_seq = crate::sticky_note::reserve_note_show_seq();
    let _txn = lock_show_txn();
    if !config_manager.get_sticky_notes_enabled()? {
        return Err("便利贴工具已禁用".to_string());
    }
    let mut result = BulkShowResult::default();
    for note in store.list()? {
        // 所有便签都登记显示序号，按事件先后裁决与排队中的 Alt+F4 谁生效（确定性）：
        // 关闭更晚则关闭任务照常隐藏；本次唤出更晚则取消更早的关闭。
        crate::sticky_note::record_note_show_seq(std::slice::from_ref(&note.id), show_seq);
        let already_visible = note.visible;
        // 已可见且窗口确实可见才跳过；visible=true 但没有可见窗口（之前回滚失败的幽灵
        // 记录）也要尝试重新显示，否则「唤出全部」永远修不好它。
        if already_visible && note_window_visible(&app, &note.id) {
            continue;
        }
        // 等锁期间用户按了 Alt+F4（关闭请求更晚）：以关闭为准，跳过这张
        if crate::sticky_note::note_close_requested_after(&note.id, show_seq) {
            continue;
        }
        // 先落盘 visible=true（不刷新 updated_at）再建窗：反过来先建窗后落盘，落盘失败
        // 就会出现「窗口已经在桌面上、数据却说它已收起」的不一致。建窗失败时再单独回滚。
        // 用返回值覆盖 note，和 `show_sticky_note` 一样把「已落盘的那份」交给建窗函数，
        // 免得以后 `show_note_window` 真去读 note.visible 时踩到旧值。
        let note = if already_visible {
            note
        } else {
            match store.mark_visible(&note.id) {
                Ok(note) => note,
                Err(error) => {
                    // 前面几张已经落盘 visible=true：返回前广播一次，别让监听方停在旧列表
                    notify_sticky_notes_changed(&app);
                    return Err(error);
                }
            }
        };
        // focus=false：批量唤出不抢焦点，用户刚点的管理窗要留在前台。
        match crate::sticky_note::show_note_window(&app, &note, false) {
            Ok(()) => {
                result.shown += 1;
                result.shown_ids.push(note.id.clone());
            }
            Err(error) => {
                // 并发唤出可能已经把窗口建好：它在桌面上，算成功，不回滚也不报失败
                if note_window_visible(&app, &note.id) {
                    crate::utils::logger::log(
                        "sticky_note",
                        &format!("唤出便签 {} 由并发调用成功: {}", note.id, error),
                    );
                    result.shown += 1;
                    result.shown_ids.push(note.id.clone());
                    continue;
                }
                crate::utils::logger::log(
                    "sticky_note",
                    &format!("唤出便签 {} 失败: {}", note.id, error),
                );
                if let Err(rollback_error) = store.revert_visibility(&note.id, false) {
                    crate::utils::logger::log(
                        "sticky_note",
                        &format!(
                            "唤出便签 {} 失败后回滚 visible=false 失败: {}",
                            note.id, rollback_error
                        ),
                    );
                    result.rollback_failed.push(note.id.clone());
                }
                result.failed.push(note.id);
            }
        }
    }
    notify_sticky_notes_changed(&app);
    Ok(result)
}

/// 删除后销毁窗口失败时的后台重试：调用方已先降级隐藏让窗口立刻从桌面消失，
/// 这里再在后台重试 destroy 几次，避免留下永远无法回收的隐藏 WebView。
fn schedule_destroy_retry(app: tauri::AppHandle, id: String) {
    tauri::async_runtime::spawn_blocking(move || {
        for attempt in 0..3u32 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if crate::sticky_note::destroy_note_window(&app, &id).is_ok() {
                return;
            }
            if attempt == 2 {
                crate::utils::logger::log(
                    "sticky_note",
                    &format!("删除便签 {id} 后多次重试销毁窗口仍失败"),
                );
            }
        }
    });
}

/// 彻底删除一张便签（数据与窗口一并移除）。
/// 顺序：先校验并删除记录（只读 / 写盘失败时窗口与数据都保持原样，不留下「记录还在、
/// 窗口已消失」的矛盾态），再销毁窗口、清理图片目录。
#[tauri::command]
pub async fn delete_sticky_note(
    app: tauri::AppHandle,
    id: String,
    store: State<'_, crate::sticky_note::NoteStore>,
    config_manager: State<'_, ConfigManager>,
) -> Result<(), String> {
    // 保持 async 以便在工作线程上等事务锁（同 `collect_sticky_note`），
    // 避免与恢复 / 唤出循环交错：删掉的便签不能被旧快照重新建窗。
    let _txn = lock_show_txn();
    // 工具已禁用：窗口由禁用分支负责销毁，这里不改写数据，保持「禁用保留数据」约定
    if !config_manager.get_sticky_notes_enabled()? {
        return Err("便利贴工具已禁用".to_string());
    }
    store.delete(&id)?;
    crate::sticky_note::forget_note_show_seq(&id);
    let destroy_result = crate::sticky_note::destroy_note_window(&app, &id);
    crate::sticky_note::delete_images(&app, &id);
    if let Err(error) = destroy_result {
        // 记录已成功删除：销毁窗口失败不能再报「删除失败」误导用户重试（记录已不存在）。
        // 降级隐藏并复位前端「删除中」状态；窗口若仍残留仍可通过 Alt+F4 关闭（关闭处理
        // 发现记录不存在会再次销毁它）。
        crate::utils::logger::log(
            "sticky_note",
            &format!("删除便签 {id} 后销毁窗口失败: {error}"),
        );
        if let Err(hide_error) = crate::sticky_note::hide_note_window(&app, &id) {
            crate::utils::logger::log(
                "sticky_note",
                &format!("删除便签 {id} 后降级隐藏窗口也失败: {hide_error}"),
            );
        }
        let label = crate::sticky_note::note_window_label(&id);
        let _ = app.emit_to(label.as_str(), "sticky-note-still-alive", "deleted");
        schedule_destroy_retry(app.clone(), id.clone());
    }
    notify_sticky_notes_changed(&app);
    Ok(())
}

/// 便利贴图片根目录（绝对路径），前端用于 convertFileSrc 构造图片地址。
#[tauri::command]
pub fn get_sticky_note_images_dir(app: tauri::AppHandle) -> Result<String, String> {
    crate::sticky_note::images_dir(&app).map(|dir| dir.to_string_lossy().to_string())
}

/// 保存剪贴板粘贴的图片，返回正文令牌中的相对路径。
/// 先校验便签存在，避免并发删除后仍重建其图片目录（孤儿文件）。
#[tauri::command]
pub fn save_sticky_note_image(
    app: tauri::AppHandle,
    note_id: String,
    base64_data: String,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<String, String> {
    store.get(&note_id)?;
    let bytes = decode_base64_media(&base64_data, "图片")?;
    // 格式由后端按字节判定并统一转码成 PNG（剪贴板给的 MIME 不可全信，见 save_image 注释）
    let rel = crate::sticky_note::save_image(&app, &note_id, &bytes)?;
    // 写入后复核便签仍存在：若并发删除（delete_sticky_note 会清理图片目录）落在
    // 写盘之前，本函数会重建已删除便签的图片目录留下孤儿文件，这里兜底清理并报错。
    if store.get(&note_id).is_err() {
        crate::sticky_note::delete_images(&app, &note_id);
        return Err("便签已删除".to_string());
    }
    Ok(rel)
}

/// 从本地文件导入一张图片（把图片文件拖进便签）。返回正文令牌中的相对路径。
///
/// 与剪贴板粘贴分开两件事：这里带来源**路径**，由后端校验扩展名与体积、再转码落盘，
/// 前端拿到令牌后照常插入 `<img data-note-img>`。
#[tauri::command]
pub fn import_sticky_note_image(
    app: tauri::AppHandle,
    note_id: String,
    path: String,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<String, String> {
    store.get(&note_id)?;
    let rel = crate::sticky_note::import_image_file(&app, &note_id, std::path::Path::new(&path))?;
    if store.get(&note_id).is_err() {
        crate::sticky_note::delete_images(&app, &note_id);
        return Err("便签已删除".to_string());
    }
    Ok(rel)
}

/// 把便签里的一张图片复制到系统剪贴板（右键「复制图片」）。
///
/// 便签图片落盘时已统一为 PNG，所以这里通常零转码就能直接粘到聊天工具 / 文档里；
/// 仍走一次 `ensure_png`：早期版本按剪贴板 MIME 落盘，目录里可能留有「.png 后缀装
/// 其它格式字节」的老文件，那种文件直接喂给 `copy_image` 会解码失败。
#[tauri::command]
pub fn copy_sticky_note_image(
    app: tauri::AppHandle,
    id: String,
    rel: String,
    clipboard: State<'_, ClipboardManager>,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<(), String> {
    // 便签已被删除时不要动用户的剪贴板（宁可报错，也别覆盖刚复制的内容）
    store.get(&id)?;
    let path = crate::sticky_note::resolve_image_path(&app, &id, &rel)?;
    let bytes = std::fs::read(&path).map_err(|e| format!("读取图片失败: {e}"))?;
    let png = crate::sticky_note::ensure_png(&bytes)?;
    clipboard
        .copy_image(&png)
        .map_err(|e| format!("复制图片失败: {e}"))
}

/// 删除便签正文里的一张图片（右键「删除图片」）：磁盘文件与正文节点都要去掉，
/// 正文节点由前端删除后照常走保存流程。
#[tauri::command]
pub fn delete_sticky_note_image(
    app: tauri::AppHandle,
    id: String,
    rel: String,
    store: State<'_, crate::sticky_note::NoteStore>,
) -> Result<(), String> {
    store.get(&id)?;
    crate::sticky_note::delete_image(&app, &id, &rel)
}

/// 应用启动/管理窗挂载时调用：把所有已钉在桌面的便签窗口重建出来。
/// 仅在工具启用时生效；不抢焦点。
///
/// # 必须保持 `async`
///
/// 这是「重启后整个应用卡死」的直接原因：本命令由 `preloadEnabledToolWindows()`
/// 在启动时调用，循环里对每张 `visible` 便签执行 `WebviewWindowBuilder::build()`。
/// 一旦改回同步命令，Windows 上每次启动都会死锁（浮球、托盘、右键菜单全部无响应），
/// 且因为便签已落盘 `visible: true`，该状态会自我延续、每次启动复现。
/// `rollback_on_failure`：单张建窗失败时是否把 visible 回滚为 false。管理窗挂载时传
/// `true`（它能立刻显示失败提示与「已收起」的重试入口）；启动预热 / 重新启用等后台
/// 路径传 `false`：用户看不到提示，回滚会让便签永久从桌面消失并失去下次启动的自愈重试。
#[tauri::command]
pub async fn restore_pinned_notes(
    app: tauri::AppHandle,
    store: State<'_, crate::sticky_note::NoteStore>,
    config_manager: State<'_, ConfigManager>,
    rollback_on_failure: Option<bool>,
) -> Result<BulkShowResult, String> {
    // 工具已禁用时直接返回：不登记显示序号、也不恢复窗口
    if !config_manager.get_sticky_notes_enabled()? {
        return Ok(BulkShowResult::default());
    }
    // 启用状态也在锁内复读：与 set_sticky_notes_enabled 的禁用分支串行，禁用完成后
    // 不会再按旧值重建已销毁的便签窗。先预留显示事件序号，锁内按当前实际列表登记。
    let show_seq = crate::sticky_note::reserve_note_show_seq();
    let _txn = lock_show_txn();
    if !config_manager.get_sticky_notes_enabled()? {
        return Ok(BulkShowResult::default());
    }
    restore_pinned_notes_inner(&app, &store, rollback_on_failure.unwrap_or(false), show_seq)
}

/// [`restore_pinned_notes`] 的实现体。抽出来是为了让「重新启用便利贴」
/// （`set_sticky_notes_enabled`）复用同一条恢复路径，避免两套逻辑各自演化。
///
/// 调用方负责确认工具处于启用态，且**必须已持有 `lock_show_txn()`**（本函数不再自行取锁，
/// 避免与调用方的锁重入死锁）。同步函数只在 **async 命令**（工作线程）里调用：命令若
/// 是同步的会在主线程 inline 执行，体内建窗（见 `window_building_commands_stay_async`
/// 守卫）会死锁。同步实现体也让调用方能安全持有 `MutexGuard`（无需跨 await）。
fn restore_pinned_notes_inner(
    app: &tauri::AppHandle,
    store: &crate::sticky_note::NoteStore,
    rollback_on_failure: bool,
    show_seq: u64,
) -> Result<BulkShowResult, String> {
    let notes = store.list()?;
    let mut result = BulkShowResult::default();
    for note in &notes {
        if !note.visible {
            continue;
        }
        // 已经可见且窗口就在桌面上：无需重建，也不登记显示序号（后台恢复不该取消
        // 用户刚按下的 Alt+F4；否则管理窗打开触发的 restore 会把关闭的便签又拉回来）
        if note_window_visible(app, &note.id) {
            continue;
        }
        crate::sticky_note::record_note_show_seq(std::slice::from_ref(&note.id), show_seq);
        // 等锁期间用户按了 Alt+F4（关闭请求更晚）：以关闭为准，跳过这张
        if crate::sticky_note::note_close_requested_after(&note.id, show_seq) {
            continue;
        }
        // 单张便签重建失败不应中断其余便签的恢复。本函数可能与管理窗挂载时的另一次
        // 恢复并发，个别窗口会因竞态返回错误；若用 `?` 直接上抛，一张便签的失败会让
        // 排在其后的所有已钉便签都恢复不出来。
        match crate::sticky_note::show_note_window(app, note, false) {
            Ok(()) => {
                result.shown += 1;
                result.shown_ids.push(note.id.clone());
            }
            Err(error) => {
                // 并发恢复（启动预热 / 管理窗挂载）可能已经把窗口建好：算成功，不回滚
                if note_window_visible(app, &note.id) {
                    crate::utils::logger::log(
                        "sticky_note",
                        &format!("恢复便签 {} 由并发调用成功: {}", note.id, error),
                    );
                    result.shown += 1;
                    result.shown_ids.push(note.id.clone());
                    continue;
                }
                crate::utils::logger::log(
                    "sticky_note",
                    &format!("恢复便签 {} 失败: {}", note.id, error),
                );
                // 管理窗发起的恢复要回滚 visible=false：否则它继续显示「已贴在桌面」，
                // 桌面上却没有窗口，用户也失去了重试入口。后台恢复（启动 / 重新启用）
                // 不回滚，保留 visible=true 以便下次启动自愈重试。
                if rollback_on_failure {
                    if let Err(rollback_error) = store.revert_visibility(&note.id, false) {
                        crate::utils::logger::log(
                            "sticky_note",
                            &format!(
                                "恢复便签 {} 失败后回滚 visible=false 失败: {}",
                                note.id, rollback_error
                            ),
                        );
                        result.rollback_failed.push(note.id.clone());
                    }
                } else {
                    result.rollback_failed.push(note.id.clone());
                }
                result.failed.push(note.id.clone());
            }
        }
    }
    // 有回滚（visible 由 true 改回 false）时广播一次，让管理窗列表立刻反映真实状态；
    // 后台恢复或全部成功时数据没变，不额外刷新。
    if rollback_on_failure && !result.failed.is_empty() {
        notify_sticky_notes_changed(app);
    }
    Ok(result)
}

/// 显示便利贴管理窗。关闭拦截仅隐藏、不销毁，便于下次快速唤出。
///
/// # 不要在这里写死窗口尺寸
///
/// 管理窗高度随内容变化（空状态一两行、便签多时受列表 max-height 收口），尺寸由前端
/// `StickyNoteManager.tsx` 按面板实测高度下发。曾经这里每次显示都 `set_size(360, 560)`，
/// 结果前端刚算好的高度一显示就被打回固定值，窗口永远是一大片空白。
/// 宽度也不需要在这里兜：窗口只隐藏不销毁，尺寸一直有效。
#[tauri::command]
pub fn show_sticky_notes_manager(
    app: tauri::AppHandle,
    config_manager: State<'_, ConfigManager>,
) -> Result<(), String> {
    let win = app
        .get_webview_window("sticky-notes-manager")
        .ok_or_else(|| "sticky-notes-manager 窗口未找到".to_string())?;
    if !STICKY_MANAGER_CLOSE_HANDLER_REGISTERED.swap(true, Ordering::SeqCst) {
        let on_close = win.clone();
        win.on_window_event(move |event| match event {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = on_close.hide();
            }
            // 窗口真被销毁时复位注册标记（同 monitor / utility-hub / screenshot-overlay）。
            // 便签窗本身就走 `destroy_note_window` 销毁重建，管理窗将来也可能被显式销毁，
            // 留着不复位就会让重建后的窗口跳过注册拦截。
            tauri::WindowEvent::Destroyed => {
                STICKY_MANAGER_CLOSE_HANDLER_REGISTERED.store(false, Ordering::SeqCst);
            }
            _ => {}
        });
    }
    let was_hidden = !win.is_visible().unwrap_or(false);
    if was_hidden {
        if let Ok(Some(pos)) = config_manager.get_window_position("sticky-notes-manager") {
            let inner = win.inner_size().unwrap_or_default();
            let (x, y) =
                clamp_position_to_workarea(pos.x, pos.y, inner.width as i32, inner.height as i32);
            win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
                x, y,
            )))
            .map_err(|e| e.to_string())?;
        }
    }
    win.show().map_err(|e| e.to_string())?;
    // 仅在实际从隐藏变为显示时通知：管理窗只 hide 不销毁，前端状态会跨隐藏保留，
    // 重新显示要清掉可能已不成立的旧提示并刷新列表；已可见时再次激活不能清掉
    // 仍然成立的失败提示。放在 set_focus 之前：聚焦失败不影响已显示的事实与通知。
    if was_hidden {
        let _ = app.emit_to("sticky-notes-manager", "sticky-manager-shown", ());
    }
    win.set_focus().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn hide_sticky_notes_manager(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("sticky-notes-manager") {
        window.hide().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// 顶层 `pub [async] fn <name>(` 声明 → (名字, 是否 async)。
    /// 只认行首声明，不认 `//` 注释行（注释里写代码示例不算）。
    fn parse_command_decl(line: &str) -> Option<(String, bool)> {
        let line = line.trim_start();
        if line.starts_with("//") {
            return None;
        }
        let rest = line.strip_prefix("pub ")?;
        let (rest, is_async) = match rest.strip_prefix("async ") {
            Some(rest) => (rest, true),
            None => (rest, false),
        };
        let after = rest.strip_prefix("fn ")?;
        let name = after.split(['(', '<']).next()?;
        if name.is_empty() {
            return None;
        }
        Some((name.to_string(), is_async))
    }

    /// 建窗命令必须 `async`。
    ///
    /// 同步命令在 Windows 上由主线程 inline 执行（此时线程正处在 WebView2 的 IPC 回调
    /// 内部），`WebviewWindowBuilder::build()` 需要的主线程再次调度永远等不到 —— 整个应用
    /// 死锁冻结。这段约束在 `create_sticky_note` / `show_sticky_note` / `show_all_notes` /
    /// `restore_pinned_notes` 的注释里各写了一遍，但只有文档、没有守卫：把某个 `async`
    /// 改回 `pub fn` 编译照过、用例照绿，只有真机点一下才炸。本用例把「会建窗 ⇒ 必须 async」
    /// 变成可执行的规则。
    #[test]
    fn window_building_commands_stay_async() {
        let all_lines: Vec<&str> = include_str!("sticky.rs").lines().collect();
        // 模块边界只认「整行就是 #[cfg(test)]」：本函数自己的注释与断言消息里也写了这个
        // 标记，按子串计数会把守卫自己数进去（实测数出 5 个）。同时钉死「测试模块在文件
        // 末尾、且只有一个」——若将来在前面又插一个测试模块，生产区会被截短（漏检）。
        let test_module_starts: Vec<usize> = all_lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.trim() == "#[cfg(test)]")
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            test_module_starts.len(),
            1,
            "本守卫假设唯一的测试模块位于文件末尾；若在前面新增测试模块，扫描范围会缩小"
        );
        let production = &all_lines[..test_module_starts[0]];

        // 以顶层 `pub [async] fn` 声明为切分点，每个函数的函数体 = 下一条声明之前的内容。
        let decls: Vec<(usize, String, bool)> = production
            .iter()
            .enumerate()
            .filter_map(|(index, raw)| {
                parse_command_decl(raw).map(|(name, is_async)| (index, name, is_async))
            })
            .collect();
        assert!(
            decls.len() >= 10,
            "只解析出 {} 个命令，切分逻辑失效（守卫会空转）",
            decls.len()
        );

        // 第三向断言（完整性）：生产区里每个 `#[tauri::command]` 都必须解析出一条顶层 `pub fn`。
        // 少了这条，只要声明的写法一变（例如把属性与 `pub async fn` 写在同一行），
        // `parse_command_decl` 就认不出来 —— 那条命令从此不在守卫的检查范围内，而用例还是绿的。
        let attribute_count = production
            .iter()
            .filter(|line| {
                !line.trim_start().starts_with("//") && line.contains("#[tauri::command]")
            })
            .count();
        assert_eq!(
            attribute_count,
            decls.len(),
            "生产区有 {attribute_count} 个 #[tauri::command]，却只解析出 {parsed} 条顶层 pub fn —— \
             有命令的声明写法没被 parse_command_decl 认出来（它不会被本守卫检查）。\
             若确实新增了非命令的顶层 pub fn，请在这里显式放行",
            parsed = decls.len()
        );

        let mut window_building: Vec<String> = Vec::new();
        for (position, (line_index, name, is_async)) in decls.iter().enumerate() {
            let end = decls
                .get(position + 1)
                .map(|(next, ..)| *next)
                .unwrap_or(production.len());
            // 整行注释先剥掉再匹配：把调用注释掉（而不是删掉）在文本层面看起来「还在」，
            // 不剥注释的守卫会被注释式变异骗过。
            let body: String = production[*line_index..end]
                .iter()
                .filter(|line| !line.trim_start().starts_with("//"))
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            // 三条路径都算「会建窗」：本模块的两个入口，以及绕过它们直接构造 builder 的写法；
            // `restore_pinned_notes_inner` 是本模块的异步恢复实现体，任何同步命令若调用它
            // 都会在建窗时死锁，故一并纳入匹配面。
            // 另外：会取 `lock_show_txn()` 的命令也必须在工作线程（async）上等待 —— 持锁
            // 异步命令要等主线程应答窗口查询，同步命令在主线程等锁会互等死锁。
            let builds_window = body.contains("show_note_window(")
                || body.contains("ensure_note_window(")
                || body.contains("restore_pinned_notes_inner(")
                || body.contains("lock_show_txn(")
                || body.contains("WebviewWindowBuilder");
            if !builds_window {
                continue;
            }
            assert!(
                *is_async,
                "`{name}` 会创建便签窗口或获取事务锁，必须声明为 async —— 同步命令在 Windows 上会死锁整个应用"
            );
            window_building.push(name.clone());
        }

        // 双向断言：既要「没有漏网的同步建窗命令」，也要「已知的建窗命令真的被扫到」。
        // 只断言前者时，切分失败（一个都没扫到）会让守卫一直绿。
        for expected in [
            "create_sticky_note",
            "show_sticky_note",
            "show_all_notes",
            "restore_pinned_notes",
            "collect_sticky_note",
            "collect_all_notes",
            "delete_sticky_note",
        ] {
            assert!(
                window_building.iter().any(|name| name == expected),
                "`{expected}` 会建窗，却没被守卫识别出（切分/匹配逻辑失效）"
            );
        }
    }
}
