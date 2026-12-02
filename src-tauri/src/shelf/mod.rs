//! 文件暂存架：清单与副本。
//!
//! 引用只记路径。易失路径上的文件在调用方返回前复制进 `shelf/files`。
//! 拖出只允许复制，删除副本前要证明路径仍在 `shelf/files` 里。
//!
//! 目录分层：清单 `shelf.json` 是纯文本，留在 Roaming（跟随用户漫游）；副本可达
//! 2GB，放在 Local（`%LOCALAPPDATA%\levitaire\shelf\files`），不参与漫游同步。

mod add;
mod delete;
mod drag_out;
mod drag_watch;
mod drop_target;
mod paste;
pub(crate) mod thumb;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::Utc;
use serde::{Deserialize, Serialize};

pub use drag_out::begin_drag;
pub use drag_watch::{
    on_mouse_down as note_mouse_down, on_mouse_up as note_mouse_up, start as start_drag_watch,
};
pub use drop_target::{bind_shelf_drop_target, disable_webview_external_drop};
pub use paste::paste_clipboard;

const MANIFEST_VERSION: u32 = 1;
pub const MAX_ITEMS: usize = 30;
pub const MAX_DRAG_ITEMS: usize = 20;
/// 易失复制与截图字节的单次上限。Drop 返回前要写完，再大源程序会取消拖放。
pub const MAX_OWNED_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_SHELF_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// 清单不可用（读不出来 / 损坏且无法备份）时，所有写操作的统一拒绝文案。
/// 具体原因在启动提示和日志里。
const READONLY_ACTION: &str = "清单不可用，本次运行不会保存修改";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ShelfKind {
    Reference,
    Owned,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelfItem {
    pub id: String,
    pub kind: ShelfKind,
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub added_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShelfFile {
    version: u32,
    #[serde(default)]
    collapsed: bool,
    items: Vec<ShelfItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelfItemDto {
    pub id: String,
    pub kind: ShelfKind,
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub added_at: String,
    pub missing: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelfSnapshot {
    pub items: Vec<ShelfItemDto>,
    pub collapsed: bool,
    pub notice: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AddStatus {
    Added,
    Topped,
    Rejected,
    Ignored,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddResult {
    pub path: String,
    pub status: AddStatus,
    pub message: Option<String>,
    pub id: Option<String>,
}

struct ShelfData {
    collapsed: bool,
    items: Vec<ShelfItem>,
    notice: Option<String>,
    next_seq: u64,
    /// 清单读不出来或无法安全重建：本次运行不改动清单文件，也不删副本。
    /// （收起/排序这类只改内存的操作不受影响。）
    readonly: bool,
}

pub struct ShelfStore {
    /// 清单、副本目录与缓存。**懒初始化**：旧版本把副本放在 Roaming，首次升级
    /// 要迁移最多 2GB 的目录（跨卷时是纯 IO），绝不能在 setup 里同步做完。
    /// 启动时由 [`Self::warm_up`] 在后台线程填充，其余访问等待同一个结果
    /// （[`Self::is_ready`]、[`Self::is_dragging`] 例外：它们只读内存，不等待）。
    inner: OnceLock<StoreInner>,
}

/// 暂存架的内部状态（清单 + 副本目录 + 缓存）。
///
/// 只是 [`ShelfStore`] 的实现细节：因为 `Deref` 的目标类型会暴露在公开接口上，
/// 这里不得不声明为 `pub`，字段仍然只在模块内可见，外部请一律通过 `ShelfStore` 使用。
pub struct StoreInner {
    manifest_path: PathBuf,
    files_dir: PathBuf,
    data: Mutex<ShelfData>,
    dragging: AtomicBool,
    /// 缩略图缓存：`{path}|{mtime}` → data URL（None 表示生成过但拿不到，避免反复重试）。
    /// 上限随 MAX_ITEMS=30，内存占用 ~1-2MB，不做持久化、不做淘汰。
    thumb_cache: Mutex<HashMap<String, Option<String>>>,
}

impl Deref for ShelfStore {
    type Target = StoreInner;

    /// 后台迁移尚未完成时**阻塞等待**（只初始化一次，其余调用方等同一个结果）。
    /// 暂存架的调用方本来就允许做文件 IO，要保证的只是启动路径（窗口、托盘、
    /// 鼠标钩子）不经过这里。
    fn deref(&self) -> &StoreInner {
        self.inner.get_or_init(StoreInner::load_default)
    }
}

impl ShelfStore {
    /// 立即返回：真正的迁移与清单读取推到后台线程（见 [`Self::warm_up`]）。
    pub fn load_default() -> Self {
        Self {
            inner: OnceLock::new(),
        }
    }

    /// 在后台线程里完成旧位置迁移（Roaming → Local）与清单读取。
    ///
    /// 未被调用也不影响正确性：首次访问暂存架时会就地完成同样的初始化，
    /// 只是那次访问要自己等。后台线程与首次访问撞在一起时，`OnceLock`
    /// 保证迁移只做一次、后来者等同一个结果。
    pub fn warm_up(&self) {
        let _ = self.inner.get_or_init(StoreInner::load_default);
    }

    /// 是否正在从架内拖出。
    ///
    /// 只读一个内存标记，**不触发**旧位置迁移：拖放目标在 `DragEnter` /
    /// `DragOver` 里高频查询（跑在 OLE 主线程上），不该为一次悬停去等几 GB 的
    /// 复制。暂存架加载完成前也不可能正在从架内拖出，此时返回 `false`。
    pub fn is_dragging(&self) -> bool {
        self.inner.get().is_some_and(StoreInner::is_dragging)
    }

    /// 后台初始化（旧位置迁移 + 读清单）是否已完成。
    ///
    /// 只做一次原子读，**不触发**初始化，供跑在主线程上的快速判断使用：
    /// 迁移没完成时调 `add_paths` 之类的读取会同步等待，等在 OLE `Drop` 里
    /// 就是整个应用一起卡住。
    pub fn is_ready(&self) -> bool {
        self.inner.get().is_some()
    }

    /// 清单与副本同根（仅用例使用；生产入口是 [`Self::load_default`]）。
    #[cfg(test)]
    pub fn open(root: PathBuf) -> Self {
        let files_dir = root.join("shelf").join("files");
        Self::open_with_files_dir(root, files_dir)
    }

    #[cfg(test)]
    fn open_with_files_dir(config_root: PathBuf, files_dir: PathBuf) -> Self {
        Self {
            inner: OnceLock::from(StoreInner::open_with_files_dir(config_root, files_dir)),
        }
    }
}

impl StoreInner {
    fn load_default() -> Self {
        // 旧版本的副本在 Roaming。搬完后清单里的绝对路径还指着旧位置，需要就地改写，
        // 否则重启后整架文件都显示「找不到」。
        let migration = crate::utils::paths::migrate_to_local(Path::new("shelf").join("files"));
        let store = Self::open_with_files_dir(
            crate::utils::paths::roaming_root(),
            migration.active.clone(),
        );
        store.rewrite_owned_paths(&migration.legacy, &migration.target);
        store
    }

    fn open_with_files_dir(config_root: PathBuf, files_dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&config_root);
        let manifest_path = config_root.join("shelf.json");
        let _ = fs::create_dir_all(&files_dir);
        let loaded = load_manifest(&manifest_path);
        let mut data = ShelfData {
            collapsed: loaded.file.collapsed,
            items: loaded.file.items,
            notice: loaded.notice,
            next_seq: 1,
            readonly: loaded.readonly,
        };
        // 清单读不出来时副本目录里的文件可能仍被原清单引用，只能原样留着；
        // 其余情况（含清单损坏被旁置）把清单之外的副本收回清单。
        let adopted = reconcile_copies(&files_dir, &mut data, !loaded.readonly);
        if adopted > 0 {
            // 收回的条目要立刻落盘，否则下次启动还会被当成孤儿。
            // 提示只占窗口里的一行，清单刚被旁置时用一句话把两件事说完。
            let over_cap = data.items.len() > MAX_ITEMS;
            match write_manifest(&manifest_path, &data) {
                Ok(()) => {
                    data.notice = Some(recovery_notice(adopted, data.notice.is_some(), over_cap));
                }
                Err(error) => {
                    crate::utils::logger::log(
                        "shelf",
                        &format!("恢复的 {adopted} 个副本没能写入清单：{error}"),
                    );
                    data.notice = Some(if data.notice.is_some() {
                        format!("清单已备份，但有 {adopted} 个副本没能记入清单")
                    } else {
                        format!("有 {adopted} 个副本没能记入清单，重启后可能再次出现")
                    });
                }
            }
        }
        Self {
            manifest_path,
            files_dir,
            data: Mutex::new(data),
            dragging: AtomicBool::new(false),
            thumb_cache: Mutex::new(HashMap::new()),
        }
    }

    /// 迁移后把仍指向 `from` 且副本确实已在 `to` 下的条目改写为新路径。
    ///
    /// **不能只看 `Owned`**：旧版本允许把暂存架自己的副本再拖回架内，形成
    /// `kind = reference`、路径指向副本目录的条目（`reconcile_copies` 也按这个
    /// 前提保留文件）。只改写 Owned 会让这类条目永远停在已经搬走的旧位置，
    /// 界面上显示「找不到」，而副本其实就在新目录里。
    ///
    /// 若条目是副本目录**正下方的普通文件**、且文件名符合本应用副本命名规则，
    /// 会被**归正为 `Owned`**：这说明它是我们自己的副本，不是用户的原文件；否则删掉
    /// 这一行只会摘掉引用，副本下次启动又会被收回。条件与 `validate_owned_delete`
    /// 保持一致，避免造出「永远删不掉」的 owned 条目。
    ///
    /// 只改「新位置确实存在同名副本」的条目：迁移失败或部分失败时保持原样，
    /// 不会把还留在旧位置的文件误标成丢失。
    ///
    /// 前缀比较大小写不敏感：域迁移、用户目录重建都可能改变 `%APPDATA%` 的盘符
    /// 或用户名大小写，裸 `strip_prefix` 会让整架条目静默留在旧路径下显示「找不到」。
    fn rewrite_owned_paths(&self, from: &Path, to: &Path) {
        // 锁内只做快照，exists()/same_tree() 一律放到锁外：域漫游或 UNC 重定向
        // 下这些调用可能阻塞数秒，拿着清单锁做会把同一时间的加入/删除一起堵死
        // （与 `list` 的约定一致）。
        let candidates: Vec<(usize, String)> = {
            let data = self.lock();
            data.items
                .iter()
                .enumerate()
                .filter(|(_, item)| strip_path_prefix_ci(Path::new(&item.path), from).is_some())
                .map(|(index, item)| (index, item.path.clone()))
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let rewrites: Vec<(usize, String, String, bool)> = candidates
            .into_iter()
            .filter_map(|(index, old_path)| {
                let rest = strip_path_prefix_ci(Path::new(&old_path), from)?;
                let candidate = to.join(rest.clone());
                if !candidate.exists() {
                    return None;
                }
                // 旧文件还在（同名冲突，或迁移时没删掉）时，只有内容一致才改写；
                // 否则保留原路径 —— 旧位置那份才是我们确认过的完整副本。
                let old = Path::new(&old_path);
                let safe_to_rewrite = !old.exists()
                    || crate::utils::paths::same_tree(old, &candidate).unwrap_or(false);
                if !safe_to_rewrite {
                    return None;
                }
                // ★ 归正为 owned 的条件必须与删除前置条件一致（`validate_owned_delete`
                //   只接受副本目录**正下方的普通文件**）：否则会造出一条永远删不掉的
                //   owned 条目，连带整批删除 / 清空一起失败。
                //   旧路径是直接子项 ⇔ 去掉前缀后只剩一个组件。
                let direct_child = rest.components().count() == 1;
                let name_is_ours = old
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| split_copy_name(name).is_some());
                let regular_file = fs::symlink_metadata(&candidate)
                    .map(|meta| meta.is_file())
                    .unwrap_or(false);
                Some((
                    index,
                    old_path,
                    candidate.display().to_string(),
                    direct_child && name_is_ours && regular_file,
                ))
            })
            .collect();
        if rewrites.is_empty() {
            return;
        }
        let mut data = self.lock();
        let mut changed = false;
        for (index, old_path, new_path, normalize) in rewrites {
            let Some(item) = data.items.get_mut(index) else {
                continue;
            };
            // 锁外做 IO 期间清单可能被增删，索引会漂移：确认还是同一条目再改写。
            if item.path == old_path {
                // ★ 旧版本允许把副本再拖回架内，形成 `kind = reference`、路径落在
                //   副本目录里的条目。文件名符合本应用生成规则（`shelf-<毫秒>-<序号>.<ext>`）
                //   就说明它其实是**我们自己的副本**：迁移时归正为 owned。否则用户
                //   删掉这行只会摘掉引用，副本仍留在目录里，下次启动又会被收回。
                if normalize {
                    item.kind = ShelfKind::Owned;
                }
                item.path = new_path;
                changed = true;
            }
        }
        // ★ 只读运行时绝不写清单。
        //
        // 现状下这里其实不会被 `readonly` 挡住：`load_manifest` 的两条只读分支
        // （读取失败 / 损坏且备份失败）返回的都是空清单，`candidates` 必为空。
        // 保留这个判断是防御将来新增「有内容但仍只读」的来源 —— 那时内存路径
        // 需要跟着迁移改写（否则整架条目本次会话显示「找不到」），但清单不能写。
        if changed && !data.readonly {
            if let Err(error) = write_manifest(&self.manifest_path, &data) {
                crate::utils::logger::log("shelf", &format!("迁移后清单改写失败: {error}"));
            }
        }
    }

    /// 取条目的媒体信息（路径 / 文件名），供缩略图命令使用。
    /// 目录一律返回 None：目录不取缩略图，也不能靠文件名猜类型（目录叫「x.mp4」时
    /// Shell 会给出文件夹封面，被当成视频缩略图展示）。
    ///
    /// 锁内只拷路径与文件名，**不做存在性检查**：引用条目可能指向离线的网络盘 /
    /// 已拔出的移动盘，`exists()` 会卡到 SMB 超时（数秒），拿着清单锁做会把同一
    /// 时间的加入/删除/刷新一起堵死（与 `list` 的约定一致）。需要判断文件是否存在
    /// 的调用方必须自己到锁外、阻塞线程里做。
    pub fn media_item(&self, id: &str) -> Option<(String, String)> {
        let data = self.lock();
        let item = data.items.iter().find(|item| item.id == id)?;
        if item.is_dir {
            return None;
        }
        Some((item.path.clone(), item.name.clone()))
    }

    pub fn thumb_get(&self, key: &str) -> Option<Option<String>> {
        self.thumb_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(key)
            .cloned()
    }

    pub fn thumb_store(&self, key: String, value: Option<String>) {
        let mut cache = self
            .thumb_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(key, value);
    }

    pub fn list(&self) -> ShelfSnapshot {
        // 先在锁内拷出清单，再在锁外做存在性检查：引用条目可能指向离线的网络盘 /
        // 已拔出的移动盘，`exists()` 会卡到 SMB 超时（数秒）。拿着清单锁做，
        // 会把同一时间的加入/删除一起堵死；调用方（shelf_list）还会把它丢到
        // 阻塞线程池，不能占住 UI 主线程。
        let (items, collapsed, notice) = {
            let data = self.lock();
            (data.items.clone(), data.collapsed, data.notice.clone())
        };
        let items = items
            .into_iter()
            .map(|item| {
                let missing = !Path::new(&item.path).exists();
                ShelfItemDto {
                    id: item.id,
                    kind: item.kind,
                    name: item.name,
                    path: item.path,
                    is_dir: item.is_dir,
                    size: item.size,
                    added_at: item.added_at,
                    missing,
                }
            })
            .collect();
        ShelfSnapshot {
            items,
            collapsed,
            notice,
        }
    }

    pub fn dismiss_notice(&self) -> Result<(), String> {
        let mut data = self.lock();
        data.notice = None;
        Ok(())
    }

    pub fn set_collapsed(&self, collapsed: bool) -> Result<(), String> {
        let mut data = self.lock();
        let previous = data.collapsed;
        data.collapsed = collapsed;
        // 清单只读时只改内存：不碰原文件，也不拦着用户收起/展开窗口。
        if data.readonly {
            return Ok(());
        }
        if let Err(error) = write_manifest(&self.manifest_path, &data) {
            data.collapsed = previous;
            return Err(error);
        }
        Ok(())
    }

    /// 按 `ids` 的顺序重写清单。必须正好是现有条目的一个排列，否则视为拖拽期间
    /// 清单已经被加入/移除改动过，让前端刷新后重来，避免按一份过期的顺序落盘。
    pub fn reorder(&self, ids: &[String]) -> Result<(), String> {
        let mut data = self.lock();
        if ids.len() != data.items.len() {
            return Err("清单已变化，请重试".to_string());
        }
        let mut remaining: std::collections::HashMap<&str, &ShelfItem> = data
            .items
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect();
        let mut next = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(item) = remaining.remove(id.as_str()) else {
                return Err("清单已变化，请重试".to_string());
            };
            next.push(item.clone());
        }
        drop(remaining);
        let previous = std::mem::replace(&mut data.items, next);
        // 只读时顺序只保留在本次运行里，不改清单文件。
        if data.readonly {
            return Ok(());
        }
        if let Err(error) = write_manifest(&self.manifest_path, &data) {
            data.items = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn add_paths(&self, paths: &[PathBuf]) -> Vec<AddResult> {
        if self.dragging.load(Ordering::SeqCst) {
            return paths
                .iter()
                .map(|path| AddResult {
                    path: path.display().to_string(),
                    status: AddStatus::Ignored,
                    message: None,
                    id: None,
                })
                .collect();
        }
        let mut data = self.lock();
        if data.readonly {
            let message = Some(READONLY_ACTION.to_string());
            return paths
                .iter()
                .map(|path| AddResult {
                    path: path.display().to_string(),
                    status: AddStatus::Rejected,
                    message: message.clone(),
                    id: None,
                })
                .collect();
        }
        let mut results = Vec::with_capacity(paths.len());
        let mut created = Vec::new();
        let mut changed = false;
        for path in paths {
            let ingested = add::ingest_one(&mut data, &self.files_dir, path);
            if let Some(path) = ingested.created {
                created.push(path);
            }
            if matches!(ingested.result.status, AddStatus::Added | AddStatus::Topped) {
                changed = true;
            }
            results.push(ingested.result);
        }
        if changed {
            if let Err(error) = write_manifest(&self.manifest_path, &data) {
                for path in &created {
                    let _ = fs::remove_file(path);
                }
                let reloaded = load_manifest(&self.manifest_path);
                data.items = reloaded.file.items;
                data.collapsed = reloaded.file.collapsed;
                data.notice = reloaded.notice.or(Some(error));
                data.readonly = data.readonly || reloaded.readonly;
                for result in &mut results {
                    if matches!(result.status, AddStatus::Added | AddStatus::Topped) {
                        result.status = AddStatus::Rejected;
                        result.message = Some("清单没有写上，这一项没有加入".to_string());
                        result.id = None;
                    }
                }
            }
        }
        results
    }

    pub fn add_png(&self, bytes: &[u8], display_name: &str) -> Result<String, String> {
        if bytes.is_empty() {
            return Err("找不到文件".to_string());
        }
        if bytes.len() as u64 > MAX_OWNED_BYTES {
            return Err("文件过大，暂存架不复制".to_string());
        }
        let mut data = self.lock();
        if data.readonly {
            return Err(READONLY_ACTION.to_string());
        }
        if data.items.len() >= MAX_ITEMS {
            return Err("暂存架已有 30 个文件".to_string());
        }
        delete::ensure_storage_writable(&self.files_dir)?;
        if owned_usage(&self.files_dir, &data.items)? + bytes.len() as u64 > MAX_SHELF_BYTES {
            return Err("暂存架已满".to_string());
        }
        let id = next_id(&mut data.next_seq);
        let path = self.files_dir.join(format!("{id}.png"));
        let partial = self.files_dir.join(format!("{id}.partial"));
        if let Err(error) = fs::write(&partial, bytes) {
            let _ = fs::remove_file(&partial);
            return Err(format!("复制失败：{error}"));
        }
        if let Err(error) = fs::rename(&partial, &path) {
            let _ = fs::remove_file(&partial);
            return Err(format!("复制失败：{error}"));
        }
        let name = unique_display_name(&data.items, display_name);
        data.items.insert(
            0,
            ShelfItem {
                id: id.clone(),
                kind: ShelfKind::Owned,
                name,
                path: path.display().to_string(),
                source_path: None,
                is_dir: false,
                size: Some(bytes.len() as u64),
                added_at: Utc::now().to_rfc3339(),
            },
        );
        if let Err(error) = write_manifest(&self.manifest_path, &data) {
            data.items.retain(|item| item.id != id);
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        Ok(id)
    }

    pub fn remove(&self, ids: &[String]) -> Result<(), String> {
        self.remove_inner(ids, false)
    }

    pub fn clear(&self) -> Result<(), String> {
        let ids: Vec<String> = self
            .lock()
            .items
            .iter()
            .map(|item| item.id.clone())
            .collect();
        self.remove_inner(&ids, true)
    }

    pub fn reveal(&self, id: &str) -> Result<(), String> {
        let data = self.lock();
        let item = data
            .items
            .iter()
            .find(|item| item.id == id)
            .ok_or_else(|| "找不到这一项".to_string())?;
        if !Path::new(&item.path).exists() {
            return Err("找不到了".to_string());
        }
        let path = item.path.clone();
        let is_dir = item.is_dir;
        drop(data);
        reveal_in_explorer(&path, is_dir)
    }

    /// 用系统默认程序打开条目。文件夹交给资源管理器打开。
    pub fn open_item(&self, id: &str) -> Result<(), String> {
        let data = self.lock();
        let item = data
            .items
            .iter()
            .find(|item| item.id == id)
            .ok_or_else(|| "找不到这一项".to_string())?;
        if !Path::new(&item.path).exists() {
            return Err("找不到了".to_string());
        }
        let path = item.path.clone();
        drop(data);
        open_in_default_app(&path)
    }

    /// 拖出前取出仍存在的路径。已失效的路径跳过；没有任何可拖出的路径时才失败。
    pub fn paths_for_drag(&self, ids: &[String]) -> Result<Vec<PathBuf>, String> {
        if ids.is_empty() {
            return Err("没有可拖出的文件".to_string());
        }
        if ids.len() > MAX_DRAG_ITEMS {
            return Err("一次最多拖出 20 个".to_string());
        }
        let data = self.lock();
        let mut paths = Vec::with_capacity(ids.len());
        let mut first_missing: Option<String> = None;
        for id in ids {
            let item = data
                .items
                .iter()
                .find(|item| item.id == *id)
                .ok_or_else(|| format!("找不到这一项：{id}"))?;
            if !Path::new(&item.path).exists() {
                first_missing.get_or_insert_with(|| item.name.clone());
                continue;
            }
            paths.push(PathBuf::from(&item.path));
        }
        if paths.is_empty() {
            return Err(match first_missing {
                Some(name) => format!("「{name}」找不到了"),
                None => "没有可拖出的文件".to_string(),
            });
        }
        Ok(paths)
    }

    pub fn set_dragging(&self, dragging: bool) {
        self.dragging.store(dragging, Ordering::SeqCst);
    }

    fn is_dragging(&self) -> bool {
        self.dragging.load(Ordering::SeqCst)
    }

    fn remove_inner(&self, ids: &[String], _clearing: bool) -> Result<(), String> {
        if delete::files_dir_is_reparse(&self.files_dir)? {
            return Err("暂存目录被重定向，已停止删除".to_string());
        }
        let mut data = self.lock();
        if data.readonly {
            return Err(READONLY_ACTION.to_string());
        }
        let snapshot = data.items.clone();
        // 先核对全部副本，再动手删。无法判断的路径（重定向、子目录等）整批作废。
        let mut planned: Vec<(ShelfItem, bool)> = Vec::new();
        let mut left_in_place = 0usize;
        for id in ids {
            let Some(item) = data.items.iter().find(|item| item.id == *id) else {
                continue;
            };
            if item.kind != ShelfKind::Owned {
                planned.push((item.clone(), false));
                continue;
            }
            // 迁移/换用户目录后仍指向旧位置的副本：文件不在暂存目录里，不能删；
            // 但清单行必须能移除，否则这一行永远删不掉，清空也会被它卡住。
            // 先做库外判断再校验：既不会对离线共享路径做属性查询（会卡数秒），
            // 也不会因为「读不到属性」把这条重新变成死行。
            let path = Path::new(&item.path);
            if matches!(delete::is_under(&self.files_dir, path), Ok(false)) {
                left_in_place += 1;
                crate::utils::logger::log(
                    "shelf",
                    &format!("副本不在暂存目录里，只移除清单记录：{}", item.path),
                );
                planned.push((item.clone(), false));
                continue;
            }
            // 落在暂存目录里但不是正下方的子路径、或沿途有重解析点：危险路径，
            // 整批作废，一个文件都不删。
            delete::validate_owned_delete(&self.files_dir, item)?;
            planned.push((item.clone(), true));
        }
        let mut finished = Vec::new();
        let mut deleted_owned = false;
        for (item, delete_copy) in &planned {
            // 引用条目只改清单；标记为 false 的 owned 条目文件留在原处。
            if *delete_copy && item.kind == ShelfKind::Owned {
                match delete::delete_owned_file(&self.files_dir, item) {
                    Ok(removed) => deleted_owned = deleted_owned || removed,
                    Err(error) => {
                        return self.finish_remove(
                            &mut data,
                            &snapshot,
                            &finished,
                            deleted_owned,
                            Err(error),
                        );
                    }
                }
            }
            finished.push(item.id.clone());
        }
        let result = self.finish_remove(&mut data, &snapshot, &finished, deleted_owned, Ok(()));
        if result.is_ok() && left_in_place > 0 {
            data.notice = Some(format!(
                "有 {left_in_place} 个副本不在暂存目录里，只移除了清单记录"
            ));
        }
        result
    }

    fn finish_remove(
        &self,
        data: &mut ShelfData,
        snapshot: &[ShelfItem],
        finished: &[String],
        deleted_owned: bool,
        result: Result<(), String>,
    ) -> Result<(), String> {
        if finished.is_empty() {
            return result;
        }
        data.items
            .retain(|item| !finished.iter().any(|id| id == &item.id));
        if let Err(error) = write_manifest(&self.manifest_path, data) {
            data.items = snapshot.to_vec();
            return Err(if deleted_owned {
                "副本已删除，但清单没写上，重启后会显示为找不到".to_string()
            } else {
                error
            });
        }
        result
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ShelfData> {
        self.data
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// 按组件比较的前缀剥离，大小写不敏感（Windows 路径）。
///
/// 只用于迁移后的清单改写：返回剩余的相对路径（仍然由组件拼成，分隔符统一）。
fn strip_path_prefix_ci(path: &Path, base: &Path) -> Option<PathBuf> {
    let path_parts: Vec<_> = path.components().collect();
    let base_parts: Vec<_> = base.components().collect();
    if path_parts.len() <= base_parts.len() {
        return None;
    }
    let matched = base_parts.iter().zip(path_parts.iter()).all(|(a, b)| {
        // 与 `add::path_key` 同口径：转小写（含非 ASCII）后比较。
        a.as_os_str().to_string_lossy().to_lowercase()
            == b.as_os_str().to_string_lossy().to_lowercase()
    });
    matched.then(|| path_parts[base_parts.len()..].iter().collect())
}

struct LoadedManifest {
    file: ShelfFile,
    notice: Option<String>,
    /// 清单读不出来（或坏了又备份不了）：原清单可能仍然有效，本次运行只读。
    readonly: bool,
}

fn empty_manifest() -> ShelfFile {
    ShelfFile {
        version: MANIFEST_VERSION,
        collapsed: false,
        items: Vec::new(),
    }
}

fn load_manifest(path: &Path) -> LoadedManifest {
    use crate::utils::storage::ReadFile;

    match crate::utils::storage::read_file(path, "暂存架清单") {
        ReadFile::Missing => LoadedManifest {
            file: empty_manifest(),
            notice: None,
            // 清单本来就不在（新装、被删、漫游配置被重置）：副本目录里剩下的
            // 只会是中断留下的副本，可以安全收回。
            readonly: false,
        },
        ReadFile::Read(text) => match serde_json::from_str::<ShelfFile>(&text) {
            Ok(file) if file.version == MANIFEST_VERSION => LoadedManifest {
                file,
                notice: None,
                readonly: false,
            },
            _ => corrupt_manifest(path),
        },
        // 能读出来但不是合法 UTF-8，同样按内容损坏处理。
        ReadFile::Corrupt => corrupt_manifest(path),
        // 读不出来（被杀毒/备份工具占用、权限、IO 错误、目录不可达）：不能当成
        // 「空清单」静默继续 —— 任意一次写入都会把原清单覆盖掉。只读运行。
        ReadFile::Failed { message } => {
            crate::utils::logger::log("shelf", &format!("清单读取失败：{message}"));
            LoadedManifest {
                file: empty_manifest(),
                // 面板只放得下一行：取 storage 提示的第一句（原因 + 是否备份），
                // 完整说明在日志里，动作类错误另用 READONLY_ACTION。
                notice: Some(first_line(&message)),
                readonly: true,
            }
        }
    }
}

/// 内容损坏：先旁置原文件；旁置成功才允许从副本目录重建，失败就整次只读。
fn corrupt_manifest(path: &Path) -> LoadedManifest {
    match crate::utils::storage::backup_corrupt_file(path, "暂存架清单") {
        Ok(backup) => {
            crate::utils::logger::log("shelf", &format!("清单已备份为 {}", backup.display()));
            LoadedManifest {
                file: empty_manifest(),
                notice: Some("清单已备份，暂存架从空列表重新开始".to_string()),
                readonly: false,
            }
        }
        Err(message) => {
            crate::utils::logger::log("shelf", &format!("清单损坏且备份失败：{message}"));
            LoadedManifest {
                file: empty_manifest(),
                notice: Some(first_line(&message)),
                readonly: true,
            }
        }
    }
}

/// 取提示的第一行，并限制长度：面板 notice 只有一行。
///
/// ★ **不能按中文句号切**：`{error}` 里是 `FormatMessageW` 的本地化文本，
/// zh-CN / ja-JP 下它本身就以「。」结尾（如「拒绝访问。 (os error 5)」），
/// 按句号切会把原因截成半句，反而丢掉关键信息。
fn first_line(message: &str) -> String {
    /// 面板一行放得下的上限；超出按字符截断（不按字节，避免切断中文）。
    const MAX_CHARS: usize = 80;
    let first = message.lines().next().unwrap_or(message).trim();
    if first.is_empty() {
        return "清单读取失败".to_string();
    }
    if first.chars().count() > MAX_CHARS {
        let mut out: String = first.chars().take(MAX_CHARS).collect();
        out.push('…');
        out
    } else {
        first.to_string()
    }
}

/// 收回提示：窗口只给 notice 留一行，所以「清单刚被旁置」「超过 30 条上限」
/// 都要压进同一句话里。上限说的是清单总数，不说成「这次恢复的 N 个超限」。
fn recovery_notice(adopted: usize, had_manifest_notice: bool, over_cap: bool) -> String {
    match (had_manifest_notice, over_cap) {
        (true, false) => format!("清单已备份，已从副本目录恢复 {adopted} 个文件"),
        (true, true) => format!("清单已备份，已恢复 {adopted} 个副本，清单超过 30 条上限"),
        (false, false) => format!("副本目录里有 {adopted} 个文件不在清单里，已恢复到暂存架"),
        (false, true) => format!("已恢复 {adopted} 个副本，清单超过 30 条上限"),
    }
}

/// 启动时核对副本目录：清掉写了一半的临时文件，把清单里没有的副本收回清单。
///
/// 不直接删孤儿副本：它们可能是唯一一份数据（易失文件的原件早就没了），
/// 也可能是清单损坏后仅剩的内容。收回清单后用户能看见、能删除，配额也按
/// 实际在册的副本统计，不会出现「清空后仍然加不进新文件」。
///
/// `adopt` 为 false（清单读不出来）时整次跳过：此时连哪些文件算孤儿都不知道。
fn reconcile_copies(files_dir: &Path, data: &mut ShelfData, adopt: bool) -> usize {
    match delete::files_dir_is_reparse(files_dir) {
        Ok(false) => {}
        Ok(true) => return 0,
        Err(error) => {
            crate::utils::logger::log("shelf", &format!("无法核对暂存目录：{error}"));
            return 0;
        }
    }
    // 清单里任何条目指向的副本名都算「在册」：引用条目也可能指向副本目录
    // （旧版本允许把副本再拖进来套一层），不能把它再收回成一条重复的 owned。
    let referenced: HashSet<String> = data
        .items
        .iter()
        .filter_map(|item| {
            Path::new(&item.path)
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
        })
        .collect();
    let entries = match fs::read_dir(files_dir) {
        Ok(entries) => entries,
        Err(error) => {
            crate::utils::logger::log("shelf", &format!("无法读取暂存目录：{error}"));
            return 0;
        }
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((id, ext)) = split_copy_name(&name) else {
            // 不是本应用生成的副本（用户自己放进去的文件等），不看也不动。
            continue;
        };
        // 在册的副本一律不动（哪怕扩展名恰好是 `.partial`）。
        if referenced.contains(&name.to_lowercase()) {
            continue;
        }
        // 清单读不出来时文件名和内容的对应关系未知，连临时文件都先不碰，
        // 等清单能读出来的那次启动再清理。
        if !adopt {
            continue;
        }
        let partial = ext.eq_ignore_ascii_case("partial");
        // 指向别处的链接既不能删也不能收回清单（删除时会被拒），原样留着。
        match delete::is_reparse(&entry.path()) {
            Ok(false) => {}
            _ => continue,
        }
        let meta = match fs::symlink_metadata(entry.path()) {
            Ok(meta) if meta.is_file() => meta,
            _ => continue,
        };
        if partial {
            // 复制/写盘中途崩溃留下的临时文件，清单永远不会引用它。
            // 正常副本的扩展名由 `add::owned_extension` 生成，**被排除在 `partial`
            // 之外** —— 用户源文件就叫 `x.partial` 时也不会与临时文件同形。
            if let Err(error) = fs::remove_file(entry.path()) {
                crate::utils::logger::log("shelf", &format!("清理临时副本 {name} 失败：{error}"));
            }
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .map(chrono::DateTime::<Utc>::from)
            .unwrap_or_else(Utc::now);
        candidates.push((modified, id.to_string(), name, meta.len()));
    }
    if candidates.is_empty() {
        return 0;
    }
    // 旧的先插入，新的最后插到最前面，和加入顺序一致。
    candidates.sort_by_key(|(modified, ..)| *modified);
    let count = candidates.len();
    for (modified, id, name, size) in candidates {
        let path = files_dir.join(&name);
        let id = if data.items.iter().any(|item| item.id == id) {
            next_id(&mut data.next_seq)
        } else {
            id
        };
        let name = unique_display_name(&data.items, &name);
        data.items.insert(
            0,
            ShelfItem {
                id,
                kind: ShelfKind::Owned,
                name,
                path: add::strip_extended_prefix(&path.to_string_lossy()),
                source_path: None,
                is_dir: false,
                size: Some(size),
                added_at: modified.to_rfc3339(),
            },
        );
    }
    count
}

/// 认出本应用生成的副本文件名，返回 `(id, 扩展名)`。
///
/// 命名规则见 [`next_id`] 与 `add::owned_extension`：`shelf-<毫秒>-<序号>.<扩展名>`，
/// 写盘中途的临时文件还会多一个前导点或 `.partial` 后缀。
fn split_copy_name(name: &str) -> Option<(&str, &str)> {
    let name = name.strip_prefix('.').unwrap_or(name);
    let (id, ext) = name.rsplit_once('.')?;
    let ext_ok =
        !ext.is_empty() && ext.len() <= 8 && ext.chars().all(|ch| ch.is_ascii_alphanumeric());
    if !ext_ok {
        return None;
    }
    let rest = id.strip_prefix("shelf-")?;
    let (millis, seq) = rest.split_once('-')?;
    let digits = |part: &str| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit());
    (digits(millis) && digits(seq)).then_some((id, ext))
}

fn write_manifest(path: &Path, data: &ShelfData) -> Result<(), String> {
    let file = ShelfFile {
        version: MANIFEST_VERSION,
        collapsed: data.collapsed,
        items: data.items.clone(),
    };
    let content = serde_json::to_string_pretty(&file).map_err(|error| error.to_string())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&temp, content).map_err(|error| format!("写入清单失败：{error}"))?;
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("替换清单失败：{error}"));
    }
    Ok(())
}

pub(crate) fn next_id(seq: &mut u64) -> String {
    *seq += 1;
    format!("shelf-{}-{}", Utc::now().timestamp_millis(), *seq)
}

/// 暂存架当前占用：只算清单里仍在册的副本。
///
/// 不能扫目录求和：清单之外的文件（清单损坏旁置、复制完成但清单没写上时崩溃）
/// 不在界面上、也删不掉，把它们算进配额会让用户「清空后仍然加不进新文件」。
pub(crate) fn owned_usage(files_dir: &Path, items: &[ShelfItem]) -> Result<u64, String> {
    let referenced: HashSet<String> = items
        .iter()
        .filter(|item| item.kind == ShelfKind::Owned)
        .filter_map(|item| {
            Path::new(&item.path)
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
        })
        .collect();
    if referenced.is_empty() {
        return Ok(0);
    }
    let mut total = 0u64;
    let entries = match fs::read_dir(files_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.to_string()),
    };
    for entry in entries.flatten() {
        if !referenced.contains(&entry.file_name().to_string_lossy().to_lowercase()) {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(meta) if meta.is_file() => meta,
            _ => continue,
        };
        total = total.saturating_add(meta.len());
    }
    Ok(total)
}

pub(crate) fn unique_display_name(items: &[ShelfItem], name: &str) -> String {
    if !items.iter().any(|item| item.name == name) {
        return name.to_string();
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    let ext = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}"))
        .unwrap_or_default();
    for index in 2..1000 {
        let candidate = format!("{stem} {index}{ext}");
        if !items.iter().any(|item| item.name == candidate) {
            return candidate;
        }
    }
    format!("{stem} {}", Utc::now().timestamp_millis())
}

fn reveal_in_explorer(path: &str, is_dir: bool) -> Result<(), String> {
    // 清单里存的是 canonicalize 后的 `\\?\` 路径；explorer 不认 verbatim 前缀。
    let shown = add::strip_extended_prefix(path);
    let argument = if is_dir {
        shown
    } else {
        format!("/select,{shown}")
    };
    crate::utils::process::hidden_command("explorer.exe")
        .arg(argument)
        .spawn()
        .map_err(|error| format!("无法打开资源管理器：{error}"))?;
    Ok(())
}

/// 用系统默认程序打开文件；文件夹会交给资源管理器。
///
/// 路径来自清单而不是前端，调用方 `open_item` 已经确认条目存在且路径仍有效，
/// 这里不需要再做路径白名单。
fn open_in_default_app(path: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        // 清单里存的是 canonicalize 后的 `\\?\` 路径；ShellExecute 不认 verbatim 前缀。
        let target = add::strip_extended_prefix(path);
        let file_wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0u16)).collect();
        let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0u16)).collect();
        // SAFETY: 两个字符串都以 NUL 结尾；返回的 HINSTANCE <= 32 表示失败。
        let result = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file_wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = result.0 as usize;
        if code <= 32 {
            return Err(format!("打开失败 (code: {code})"));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试根目录放在 Local AppData，不放进 Temp。
    /// 放进 Temp 的文件会被当成易失路径复制，引用相关的断言就失真了。
    fn scratch(name: &str) -> PathBuf {
        let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
        let root = base.join("levitaire-shelf-tests").join(format!(
            "{name}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_millis()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    /// 缩略图命令取条目信息：只返回路径与文件名，不做存在性检查（存在性由调用方
    /// 在锁外、阻塞线程里判断）；目录与未知 id 一律 None。
    #[test]
    fn media_item_returns_path_and_name_without_touching_the_disk() {
        let root = scratch("media-item");
        let store = ShelfStore::open(root.join("app"));
        let file = root.join("照片.jpg");
        fs::write(&file, b"jpg").unwrap();
        let dir = root.join("素材");
        fs::create_dir_all(&dir).unwrap();
        let file_id = store.add_paths(std::slice::from_ref(&file))[0]
            .id
            .clone()
            .unwrap();
        let dir_id = store.add_paths(&[dir])[0].id.clone().unwrap();

        let (path, name) = store.media_item(&file_id).expect("文件条目应返回媒体信息");
        assert_eq!(Path::new(&path), file);
        assert_eq!(name, "照片.jpg");
        // 文件消失后仍然返回信息：这里不再做 exists()，不存在与否交给调用方判断。
        fs::remove_file(&file).unwrap();
        assert!(store.media_item(&file_id).is_some());
        assert!(store.media_item(&dir_id).is_none(), "目录不取缩略图");
        assert!(store.media_item("missing").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reference_does_not_copy_into_shelf_files() {
        let root = scratch("ref");
        let store = ShelfStore::open(root.clone());
        let file = root.join("报告.pdf");
        fs::write(&file, b"pdf").unwrap();
        let results = store.add_paths(&[file.clone()]);
        assert_eq!(results[0].status, AddStatus::Added);
        let saved = fs::read_dir(root.join("shelf").join("files"))
            .unwrap()
            .count();
        assert_eq!(saved, 0);
        let listed = store.list();
        assert_eq!(listed.items[0].kind, ShelfKind::Reference);
        assert!(listed.items[0].path.to_lowercase().ends_with("报告.pdf"));
        assert!(!listed.items[0].missing);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn volatile_file_is_copied_and_deduped_by_source_path() {
        let root = scratch("vol");
        let store = ShelfStore::open(root.join("app"));
        let source = std::env::temp_dir().join(format!("shelf-src-{}.txt", std::process::id()));
        fs::write(&source, b"hello").unwrap();
        let first = store.add_paths(&[source.clone()]);
        assert_eq!(first[0].status, AddStatus::Added);
        let copied = store.list().items[0].path.clone();
        assert!(Path::new(&copied).exists());
        assert_ne!(copied, source.display().to_string());
        fs::remove_file(&source).unwrap();
        assert!(!store.list().items[0].missing);
        fs::write(&source, b"hello").unwrap();
        let second = store.add_paths(&[source.clone()]);
        assert_eq!(second[0].status, AddStatus::Topped);
        assert_eq!(store.list().items.len(), 1);
        let _ = fs::remove_file(&source);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prefixed_temp_path_is_still_volatile() {
        let temp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        assert!(add::is_volatile(&temp.join("a.txt")));
    }

    #[test]
    fn volatile_directory_is_rejected() {
        let root = scratch("voldir");
        let store = ShelfStore::open(root.join("app"));
        let dir = std::env::temp_dir().join(format!("shelf-dir-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let results = store.add_paths(&[dir.clone()]);
        assert_eq!(results[0].status, AddStatus::Rejected);
        assert!(results[0]
            .message
            .as_deref()
            .unwrap()
            .contains("临时文件夹"));
        assert!(store.list().items.is_empty());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stable_directory_is_a_reference() {
        let root = scratch("dir");
        let store = ShelfStore::open(root.join("app"));
        let dir = root.join("docs");
        fs::create_dir_all(&dir).unwrap();
        let results = store.add_paths(&[dir]);
        assert_eq!(results[0].status, AddStatus::Added);
        assert!(store.list().items[0].is_dir);
        assert_eq!(
            fs::read_dir(root.join("app").join("shelf").join("files"))
                .unwrap()
                .count(),
            0
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn repeated_directory_joins_are_topped_not_duplicated() {
        let root = scratch("dirdup");
        let store = ShelfStore::open(root.join("app"));
        let dir = root.join("docs");
        fs::create_dir_all(&dir).unwrap();
        let file = root.join("报告.pdf");
        fs::write(&file, b"pdf").unwrap();

        assert_eq!(store.add_paths(&[dir.clone()])[0].status, AddStatus::Added);
        assert_eq!(store.add_paths(&[file])[0].status, AddStatus::Added);
        let second = store.add_paths(&[dir]);
        assert_eq!(second[0].status, AddStatus::Topped);

        let items = store.list().items;
        assert_eq!(items.len(), 2);
        assert!(items[0].is_dir);
        assert!(items[0].path.to_lowercase().ends_with("docs"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn item_cap_rejects_the_31st() {
        let root = scratch("cap");
        let store = ShelfStore::open(root.join("app"));
        for index in 0..MAX_ITEMS {
            let file = root.join(format!("f{index}.txt"));
            fs::write(&file, b"x").unwrap();
            assert_eq!(store.add_paths(&[file])[0].status, AddStatus::Added);
        }
        let extra = root.join("overflow.txt");
        fs::write(&extra, b"x").unwrap();
        let rejected = store.add_paths(&[extra]);
        assert_eq!(rejected[0].status, AddStatus::Rejected);
        assert_eq!(store.list().items.len(), MAX_ITEMS);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn directory_cap_rejects_the_31st() {
        let root = scratch("dircap");
        let store = ShelfStore::open(root.join("app"));
        for index in 0..MAX_ITEMS {
            let dir = root.join(format!("d{index}"));
            fs::create_dir_all(&dir).unwrap();
            assert_eq!(store.add_paths(&[dir])[0].status, AddStatus::Added);
        }
        let overflow = root.join("overflow-dir");
        fs::create_dir_all(&overflow).unwrap();
        let rejected = store.add_paths(&[overflow]);
        assert_eq!(rejected[0].status, AddStatus::Rejected);
        assert_eq!(rejected[0].message.as_deref(), Some("暂存架已有 30 个文件"));
        assert_eq!(store.list().items.len(), MAX_ITEMS);
        // 满架时重复拖入已在架上的目录：置顶而不是被上限拒绝。
        let topped = store.add_paths(&[root.join("d0")]);
        assert_eq!(topped[0].status, AddStatus::Topped);
        assert_eq!(store.list().items.len(), MAX_ITEMS);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reorder_persists_and_rejects_a_stale_list() {
        let root = scratch("order");
        let store = ShelfStore::open(root.join("app"));
        let mut ids = Vec::new();
        for name in ["a.txt", "b.txt", "c.txt"] {
            let file = root.join(name);
            fs::write(&file, b"x").unwrap();
            ids.push(store.add_paths(&[file])[0].id.clone().unwrap());
        }
        // 新条目在最上面：加入顺序是 a,b,c，清单顺序就是 c,b,a。
        assert_eq!(
            store
                .list()
                .items
                .iter()
                .map(|item| item.id.clone())
                .collect::<Vec<_>>(),
            vec![ids[2].clone(), ids[1].clone(), ids[0].clone()]
        );
        let desired = vec![ids[0].clone(), ids[2].clone(), ids[1].clone()];
        store.reorder(&desired).unwrap();
        assert_eq!(
            store
                .list()
                .items
                .iter()
                .map(|item| item.id.clone())
                .collect::<Vec<_>>(),
            desired
        );
        // 顺序随清单落盘，重新打开后仍然是这个顺序。
        let reopened = ShelfStore::open(root.join("app"));
        assert_eq!(
            reopened
                .list()
                .items
                .iter()
                .map(|item| item.id.clone())
                .collect::<Vec<_>>(),
            desired
        );
        // 重复 id 或数量对不上的过期顺序整次拒绝，现有顺序不变。
        assert!(reopened
            .reorder(&[ids[0].clone(), ids[0].clone(), ids[1].clone()])
            .is_err());
        assert!(reopened.reorder(&[ids[0].clone()]).is_err());
        assert_eq!(
            reopened
                .list()
                .items
                .iter()
                .map(|item| item.id.clone())
                .collect::<Vec<_>>(),
            desired
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// 副本从 Roaming 搬到 Local 后，清单里记录的旧绝对路径必须就地改写，
    /// 否则重启后整架文件都会显示「找不到」。
    #[test]
    fn owned_paths_are_rewritten_after_directory_migration() {
        let root = scratch("relocate");
        let config_root = root.join("roaming");
        let data_root = root.join("local");
        let old_files = config_root.join("shelf").join("files");
        let new_files = data_root.join("shelf").join("files");
        fs::create_dir_all(&old_files).unwrap();
        fs::create_dir_all(&new_files).unwrap();
        let copy_name = "shelf-1730000000001-1.txt";
        fs::write(old_files.join(copy_name), b"x").unwrap();
        // 清单里的路径大小写与当前 `%APPDATA%` 不一致（域迁移 / 用户目录重建后
        // 可能出现）：前缀比较必须大小写不敏感，否则整架条目都不会被改写。
        let stored_path =
            PathBuf::from(old_files.display().to_string().to_uppercase()).join(copy_name);
        let manifest = config_root.join("shelf.json");
        fs::write(
            &manifest,
            format!(
                r#"{{"version":1,"collapsed":false,"items":[{{"id":"shelf-1730000000001-1","kind":"owned","name":"a.txt","path":{:?},"isDir":false,"size":1,"addedAt":"2026-01-01T00:00:00Z"}}]}}"#,
                stored_path.display().to_string()
            ),
        )
        .unwrap();

        // 模拟迁移：文件搬到 Local，清单还没改。
        fs::rename(old_files.join(copy_name), new_files.join(copy_name)).unwrap();
        let store = ShelfStore::open_with_files_dir(config_root.clone(), new_files.clone());
        store.rewrite_owned_paths(&old_files, &new_files);

        let listed = store.list();
        assert_eq!(Path::new(&listed.items[0].path), new_files.join(copy_name));
        assert!(!listed.items[0].missing);

        // 改写结果已落盘，重启后同样是新路径。
        let reopened = ShelfStore::open_with_files_dir(
            config_root,
            root.join("local").join("shelf").join("files"),
        );
        assert_eq!(
            Path::new(&reopened.list().items[0].path),
            new_files.join(copy_name)
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// 旧版本允许把副本再拖回架内，形成指向副本目录的 reference 条目。
    /// 迁移后这类路径也必须改写：副本明明已搬到新目录，条目不能永远显示「找不到」。
    #[test]
    fn reference_paths_into_the_moved_copy_dir_are_rewritten_after_migration() {
        let root = scratch("relocate-ref");
        let config_root = root.join("roaming");
        let old_files = config_root.join("shelf").join("files");
        let new_files = root.join("local").join("shelf").join("files");
        fs::create_dir_all(&old_files).unwrap();
        fs::create_dir_all(&new_files).unwrap();
        let copy_name = "shelf-1730000000001-1.txt";
        fs::write(
            config_root.join("shelf.json"),
            format!(
                r#"{{"version":1,"collapsed":false,"items":[{{"id":"ref-1","kind":"reference","name":"a.txt","path":{:?},"isDir":false,"size":1,"addedAt":"2026-01-01T00:00:00Z"}}]}}"#,
                old_files.join(copy_name).display().to_string()
            ),
        )
        .unwrap();
        fs::write(old_files.join(copy_name), b"x").unwrap();
        // 模拟迁移：文件搬到 Local，清单还没改。
        fs::rename(old_files.join(copy_name), new_files.join(copy_name)).unwrap();

        let store = ShelfStore::open_with_files_dir(config_root.clone(), new_files.clone());
        store.rewrite_owned_paths(&old_files, &new_files);

        let listed = store.list();
        assert_eq!(
            listed.items[0].kind,
            ShelfKind::Owned,
            "落在副本目录里的旧 reference 应归正为 owned"
        );
        assert_eq!(Path::new(&listed.items[0].path), new_files.join(copy_name));
        assert!(!listed.items[0].missing);

        // 改写结果必须落盘；归正后按副本语义处理：移除会删掉副本，
        // 不会留下一个下次启动又被收回的孤儿文件。
        let reopened = ShelfStore::open_with_files_dir(config_root, new_files.clone());
        let items = reopened.list().items;
        assert_eq!(items[0].kind, ShelfKind::Owned);
        assert_eq!(Path::new(&items[0].path), new_files.join(copy_name));
        reopened.remove(&[items[0].id.clone()]).unwrap();
        assert!(!new_files.join(copy_name).exists(), "归正后移除应删掉副本");
        let _ = fs::remove_dir_all(&root);
    }

    /// 归正只对「副本目录正下方的普通文件」生效：嵌套路径即便名字像副本也保持
    /// reference —— 否则会造出 `validate_owned_delete` 拒绝删除的 owned 条目，
    /// 连带整批删除 / 清空一起失败。
    #[test]
    fn nested_reference_paths_are_rewritten_but_kept_as_references() {
        let root = scratch("relocate-ref-nested");
        let config_root = root.join("roaming");
        let old_files = config_root.join("shelf").join("files");
        let new_files = root.join("local").join("shelf").join("files");
        let name = "shelf-1730000000001-1.txt";
        fs::create_dir_all(old_files.join("sub")).unwrap();
        fs::create_dir_all(new_files.join("sub")).unwrap();
        fs::write(
            config_root.join("shelf.json"),
            format!(
                r#"{{"version":1,"collapsed":false,"items":[{{"id":"ref-2","kind":"reference","name":"a.txt","path":{:?},"isDir":false,"size":1,"addedAt":"2026-01-01T00:00:00Z"}}]}}"#,
                old_files.join("sub").join(name).display().to_string()
            ),
        )
        .unwrap();
        fs::write(old_files.join("sub").join(name), b"x").unwrap();
        fs::rename(
            old_files.join("sub").join(name),
            new_files.join("sub").join(name),
        )
        .unwrap();

        let store = ShelfStore::open_with_files_dir(config_root, new_files.clone());
        store.rewrite_owned_paths(&old_files, &new_files);
        let listed = store.list();
        assert_eq!(
            listed.items[0].kind,
            ShelfKind::Reference,
            "嵌套路径不能归正为 owned"
        );
        assert_eq!(
            Path::new(&listed.items[0].path),
            new_files.join("sub").join(name)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn removing_a_reference_leaves_the_source() {
        let root = scratch("rmref");
        let store = ShelfStore::open(root.join("app"));
        let file = root.join("keep.txt");
        fs::write(&file, b"x").unwrap();
        let id = store.add_paths(&[file.clone()])[0].id.clone().unwrap();
        store.remove(&[id]).unwrap();
        assert!(file.exists());
        assert!(store.list().items.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn opening_a_removed_reference_is_rejected() {
        let root = scratch("open-missing");
        let store = ShelfStore::open(root.join("app"));
        assert!(store.open_item("missing").is_err());
        let file = root.join("gone.txt");
        fs::write(&file, b"x").unwrap();
        let id = store.add_paths(&[file.clone()])[0].id.clone().unwrap();
        fs::remove_file(&file).unwrap();
        let error = store.open_item(&id).unwrap_err();
        assert!(error.contains("找不到了"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn removing_owned_deletes_only_the_copy() {
        let root = scratch("rmown");
        let store = ShelfStore::open(root.join("app"));
        let outside = root.join("outside.png");
        fs::write(&outside, b"png").unwrap();
        let id = store.add_png(b"png-bytes", "截图.png").unwrap();
        let owned = store.list().items[0].path.clone();
        store.remove(&[id]).unwrap();
        assert!(!Path::new(&owned).exists());
        assert!(outside.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_volatile_file_is_not_stored_as_reference() {
        let root = scratch("big");
        let store = ShelfStore::open(root.join("app"));
        let source = std::env::temp_dir().join(format!("shelf-big-{}.bin", std::process::id()));
        let file = fs::File::create(&source).unwrap();
        file.set_len(MAX_OWNED_BYTES + 1).unwrap();
        let results = store.add_paths(&[source.clone()]);
        assert_eq!(results[0].status, AddStatus::Rejected);
        assert!(store.list().items.is_empty());
        let _ = fs::remove_file(&source);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bad_version_moves_the_manifest_aside() {
        let root = scratch("ver");
        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("shelf.json"), r#"{"version":9,"items":[]}"#).unwrap();
        let store = ShelfStore::open(app.clone());
        assert!(store.list().items.is_empty());
        assert!(store.list().notice.unwrap().contains("备份"));
        assert!(fs::read_dir(&app).unwrap().flatten().any(|entry| entry
            .file_name()
            .to_string_lossy()
            .contains("shelf.json.bak")));
        let _ = fs::remove_dir_all(&root);
    }

    /// 清单损坏后只剩副本目录时，副本要能重新出现在清单里：
    /// 否则它们既看不见也删不掉，配额还会一直被占着。
    #[test]
    fn copies_outside_the_manifest_are_recovered() {
        let root = scratch("recover");
        let app = root.join("app");
        let files = app.join("shelf").join("files");
        fs::create_dir_all(&files).unwrap();
        let kept = files.join("shelf-1730000000001-1.png");
        fs::write(&kept, b"one").unwrap();
        fs::write(files.join("shelf-1730000000002-2.txt"), b"two").unwrap();
        // 复制/写盘中途崩溃的临时文件与用户自己放进去的文件都不该被收回。
        fs::write(files.join("shelf-1730000000003-3.partial"), b"half").unwrap();
        fs::write(files.join(".shelf-1730000000004-4.partial"), b"half").unwrap();
        fs::write(files.join("notes.txt"), b"mine").unwrap();
        fs::write(app.join("shelf.json"), "{ broken").unwrap();

        let store = ShelfStore::open(app.clone());
        let listed = store.list();
        assert_eq!(listed.items.len(), 2);
        assert!(listed
            .items
            .iter()
            .all(|item| item.kind == ShelfKind::Owned));
        assert!(listed.items.iter().all(|item| !item.missing));
        assert!(listed.notice.as_deref().unwrap_or("").contains("恢复"));
        assert!(!files.join("shelf-1730000000003-3.partial").exists());
        assert!(!files.join(".shelf-1730000000004-4.partial").exists());
        assert!(files.join("notes.txt").exists());

        // 收回的条目已落盘：重启不会重复收回，也能像普通条目一样删掉。
        let reopened = ShelfStore::open(app.clone());
        assert_eq!(reopened.list().items.len(), 2);
        let recovered = reopened
            .list()
            .items
            .iter()
            .find(|item| item.path.ends_with("shelf-1730000000001-1.png"))
            .cloned()
            .expect("副本应已收回清单");
        reopened.remove(&[recovered.id]).unwrap();
        assert!(!kept.exists());
        assert_eq!(reopened.list().items.len(), 1);

        // 「清空」把收回的副本一并从暂存目录删掉，配额随之归零。
        reopened.clear().unwrap();
        assert!(reopened.list().items.is_empty());
        assert_eq!(
            fs::read_dir(&files).unwrap().flatten().count(),
            1,
            "清空后只剩用户自己放进去的 notes.txt"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// 源文件的扩展名恰好是 `.partial` 且来自易失目录（会被复制）时，副本**不能**
    /// 沿用这个扩展名：暂存目录里的 `*.partial` 是写盘临时文件，清单丢失/损坏后会被
    /// 启动核对删除。这里验证副本改用了中性扩展名，从而在清单丢失后能被正常收回。
    #[test]
    fn a_source_named_partial_is_not_stored_looking_like_a_temp_file() {
        let root = scratch("partial-ext");
        let app = root.join("app");
        let source =
            std::env::temp_dir().join(format!("shelf-partial-src-{}.partial", std::process::id()));
        fs::write(&source, b"only copy").unwrap();

        let store = ShelfStore::open(app.clone());
        assert_eq!(
            store.add_paths(std::slice::from_ref(&source))[0].status,
            AddStatus::Added
        );
        let stored = store.list().items[0].path.clone();
        assert!(
            !stored.to_lowercase().ends_with(".partial"),
            "副本不能与临时文件同形：{stored}"
        );
        assert!(Path::new(&stored).exists());

        // 清单丢失后重建：副本必须被收回，而不是被当成临时文件清掉。
        fs::remove_file(app.join("shelf.json")).unwrap();
        let reopened = ShelfStore::open(app);
        let listed = reopened.list();
        assert_eq!(listed.items.len(), 1);
        let recovered = PathBuf::from(&listed.items[0].path);
        assert_eq!(fs::read(&recovered).unwrap(), b"only copy");
        let _ = fs::remove_file(&source);
        let _ = fs::remove_dir_all(&root);
    }

    /// 验收流程：放入易失文件 → 清单损坏 → 重启收回 → 清空后配额归零。
    #[test]
    fn corrupt_manifest_recovery_then_clear_frees_the_quota() {
        let root = scratch("acceptance");
        let app = root.join("app");
        let files = app.join("shelf").join("files");
        let store = ShelfStore::open(app.clone());
        let sources: Vec<PathBuf> = (0..2)
            .map(|index| {
                std::env::temp_dir().join(format!(
                    "shelf-acceptance-{}-{index}.txt",
                    std::process::id()
                ))
            })
            .collect();
        for source in &sources {
            fs::write(source, b"payload").unwrap();
        }
        let added = store.add_paths(&sources);
        assert!(added.iter().all(|result| result.status == AddStatus::Added));
        assert_eq!(store.list().items.len(), 2);
        drop(store);

        fs::write(app.join("shelf.json"), "{ broken").unwrap();
        let reopened = ShelfStore::open(app.clone());
        let listed = reopened.list();
        assert_eq!(listed.items.len(), 2, "清单损坏后副本应全部收回");
        assert!(listed.notice.as_deref().unwrap_or("").contains("恢复"));
        let usage = {
            let data = reopened.lock();
            owned_usage(&files, &data.items).unwrap()
        };
        assert_eq!(usage, 2 * b"payload".len() as u64, "配额应计入收回的副本");

        reopened.clear().unwrap();
        assert!(reopened.list().items.is_empty());
        assert_eq!(
            fs::read_dir(&files).unwrap().flatten().count(),
            0,
            "清空后副本与配额都应归零"
        );
        for source in &sources {
            let _ = fs::remove_file(source);
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// 清单整个不见了（被删、漫游配置重置）时也要把副本收回，并给出对应提示。
    #[test]
    fn copies_are_recovered_when_the_manifest_is_gone() {
        let root = scratch("recover-missing");
        let app = root.join("app");
        let files = app.join("shelf").join("files");
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("shelf-1730000000001-1.txt"), b"one").unwrap();

        let store = ShelfStore::open(app);
        let listed = store.list();
        assert_eq!(listed.items.len(), 1);
        assert!(listed
            .notice
            .as_deref()
            .unwrap_or("")
            .contains("不在清单里"));
        let _ = fs::remove_dir_all(&root);
    }

    /// 上限提示说的是「清单总数超限」，不能和「本次只恢复了 1 个」互相矛盾。
    #[test]
    fn recovery_notice_reports_the_list_total_not_the_recovered_count() {
        let plain = recovery_notice(1, false, true);
        assert!(plain.contains("1 个副本"));
        assert!(plain.contains("清单超过 30 条上限"));
        let backed_up = recovery_notice(2, true, true);
        assert!(backed_up.contains("清单已备份"));
        assert!(backed_up.contains("清单超过 30 条上限"));
        assert!(!recovery_notice(2, false, false).contains("上限"));
    }

    /// 本地化系统错误文本本身可能带「。」（zh-CN 的 `FormatMessageW` 就是如此），
    /// 提示不能按句号切——那会把原因截成半句。
    #[test]
    fn notice_keeps_localized_error_text_instead_of_splitting_at_a_full_stop() {
        let message = "暂存架清单读取失败（拒绝访问。 (os error 5)），已尽力备份。为避免覆盖原数据，本次运行不会保存任何修改";
        let notice = first_line(message);
        assert!(notice.contains("os error 5"), "原因被截断：{notice}");
        assert!(notice.chars().count() <= 81);
    }

    /// 清单在、但读不出来（这里是同名目录占位）：既不能收回，也不能删临时文件，
    /// 更不能把原清单位置覆盖掉。
    #[test]
    fn unreadable_manifest_leaves_copies_untouched() {
        let root = scratch("untrusted");
        let app = root.join("app");
        let files = app.join("shelf").join("files");
        fs::create_dir_all(&files).unwrap();
        let copy = files.join("shelf-1730000000001-1.txt");
        fs::write(&copy, b"keep").unwrap();
        let partial = files.join("shelf-1730000000002-2.partial");
        fs::write(&partial, b"half").unwrap();
        fs::create_dir_all(app.join("shelf.json")).unwrap();

        let store = ShelfStore::open(app.clone());
        let listed = store.list();
        assert!(listed.items.is_empty());
        assert!(listed.notice.as_deref().unwrap_or("").contains("读取失败"));
        assert!(
            listed.notice.as_deref().unwrap_or("").chars().count() <= 81,
            "面板只放得下一行，超长要截断"
        );
        assert!(copy.exists(), "清单读不出来时不能收回或删除副本");
        assert!(partial.exists(), "清单读不出来时连临时文件也不能动");
        assert!(app.join("shelf.json").is_dir(), "不能覆盖原清单位置");

        // 本次运行只读：加入、删除、清空都拒绝，收起/排序这类纯内存操作照常。
        let source =
            std::env::temp_dir().join(format!("shelf-readonly-{}.txt", std::process::id()));
        fs::write(&source, b"x").unwrap();
        let rejected = store.add_paths(std::slice::from_ref(&source));
        assert_eq!(rejected[0].status, AddStatus::Rejected);
        assert!(rejected[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("不会保存修改"));
        assert!(store.add_png(b"png", "截图.png").is_err());
        assert!(store.clear().is_err());
        assert_eq!(fs::read_dir(&files).unwrap().flatten().count(), 2);
        store.set_collapsed(true).unwrap();
        assert!(store.list().collapsed);
        assert!(app.join("shelf.json").is_dir());
        let _ = fs::remove_file(&source);
        let _ = fs::remove_dir_all(&root);
    }

    /// 能读出来但不是合法 UTF-8：按内容损坏处理，备份后可以重建并正常写回。
    #[test]
    fn invalid_utf8_manifest_is_backed_up_and_rebuilt() {
        let root = scratch("utf8");
        let app = root.join("app");
        let files = app.join("shelf").join("files");
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("shelf-1730000000001-1.txt"), b"one").unwrap();
        fs::write(app.join("shelf.json"), [0xFF, 0xFE, 0x00]).unwrap();

        let store = ShelfStore::open(app.clone());
        let listed = store.list();
        assert_eq!(listed.items.len(), 1);
        assert!(listed.notice.as_deref().unwrap_or("").contains("备份"));
        assert!(fs::read_dir(&app).unwrap().flatten().any(|entry| entry
            .file_name()
            .to_string_lossy()
            .contains("shelf.json.bak")));
        // 重建后不是只读，写入正常落盘。
        store.set_collapsed(true).unwrap();
        assert!(store.list().collapsed);
        let reopened = ShelfStore::open(app);
        assert!(reopened.list().collapsed);
        assert_eq!(reopened.list().items.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// 加入规则第 3 条：暂存架自己的副本不能再拖回来套一层。
    #[test]
    fn a_copy_inside_the_shelf_dir_is_rejected() {
        let root = scratch("inside");
        let store = ShelfStore::open(root.join("app"));
        let files = root.join("app").join("shelf").join("files");
        let copy = files.join("shelf-1730000000001-1.txt");
        fs::write(&copy, b"x").unwrap();
        let results = store.add_paths(&[copy]);
        assert_eq!(results[0].status, AddStatus::Rejected);
        assert!(results[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("暂存架里的副本"));
        assert!(store.list().items.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    /// 配额只算清单里在册的副本：目录里的无主文件不能把「暂存架已满」一直占着。
    #[test]
    fn usage_counts_only_copies_in_the_manifest() {
        let root = scratch("usage");
        let store = ShelfStore::open(root.join("app"));
        let files = root.join("app").join("shelf").join("files");
        let source = std::env::temp_dir().join(format!("shelf-usage-{}.txt", std::process::id()));
        fs::write(&source, b"12345").unwrap();
        assert_eq!(
            store.add_paths(std::slice::from_ref(&source))[0].status,
            AddStatus::Added
        );
        fs::write(files.join("shelf-1730000000009-9.bin"), vec![0u8; 4096]).unwrap();
        fs::write(files.join("notes.txt"), vec![0u8; 4096]).unwrap();
        let usage = {
            let data = store.lock();
            owned_usage(&files, &data.items).unwrap()
        };
        assert_eq!(usage, 5);
        let _ = fs::remove_file(&source);
        let _ = fs::remove_dir_all(&root);
    }

    /// 副本目录被重定向时不做回收：链接后面的文件不是我们能判断归属的。
    #[test]
    fn junction_files_dir_is_not_reconciled() {
        let root = scratch("junction-recover");
        let real = root.join("real");
        let link = root.join("app").join("shelf").join("files");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::write(real.join("shelf-1730000000001-1.txt"), b"keep").unwrap();
        fs::write(real.join("shelf-1730000000002-2.partial"), b"keep").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !made {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let store = ShelfStore::open(root.join("app"));
        assert!(store.list().items.is_empty());
        assert!(real.join("shelf-1730000000001-1.txt").exists());
        assert!(real.join("shelf-1730000000002-2.partial").exists());
        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(&root);
    }

    /// 只认 `shelf-<毫秒>-<序号>.<扩展名>`；不认识的（用户自己放的、旧格式的）不碰。
    #[test]
    fn copy_names_are_recognized_by_their_shape() {
        assert_eq!(
            split_copy_name("shelf-1730000000001-1.png"),
            Some(("shelf-1730000000001-1", "png"))
        );
        assert_eq!(
            split_copy_name(".shelf-1730000000001-1.partial"),
            Some(("shelf-1730000000001-1", "partial"))
        );
        assert_eq!(split_copy_name("notes.txt"), None);
        assert_eq!(split_copy_name("shelf-abc-1.png"), None);
        assert_eq!(split_copy_name("shelf-1730000000001-x.png"), None);
        assert_eq!(split_copy_name("shelf-1730000000001-1.too_long"), None);
        assert_eq!(split_copy_name("shelf-1730000000001-1.abcdefghi"), None);
        assert_eq!(split_copy_name("shelf-1730000000001-1"), None);
    }

    /// 旧版本可能留下扩展名是 `.partial` 的在册副本（现在 `owned_extension` 已排除
    /// 这个扩展名）。清单里还引用着它时，启动核对绝不能把它当临时文件删掉。
    #[test]
    fn referenced_copy_with_a_partial_extension_is_kept() {
        let root = scratch("partial-ext-ref");
        let app = root.join("app");
        let files = app.join("shelf").join("files");
        fs::create_dir_all(&files).unwrap();
        let name = "shelf-1730000000001-1.partial";
        fs::write(files.join(name), b"data").unwrap();
        fs::write(
            app.join("shelf.json"),
            format!(
                r#"{{"version":1,"collapsed":false,"items":[{{"id":"shelf-1730000000001-1","kind":"owned","name":"x.partial","path":{:?},"isDir":false,"size":4,"addedAt":"2026-01-01T00:00:00Z"}}]}}"#,
                files.join(name).display().to_string()
            ),
        )
        .unwrap();

        let store = ShelfStore::open(app);
        assert_eq!(store.list().items.len(), 1);
        assert!(files.join(name).exists(), "在册副本不能被当临时文件删掉");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hdrop_payload_is_wide_and_has_no_extended_prefix() {
        let bytes = drag_out::hdrop_bytes(&[PathBuf::from(r"\\?\D:\文档\报告.pdf")]);
        assert!(bytes.len() > 20);
        let wide = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
        assert_eq!(wide, 1, "fWide 必须为 TRUE");
        let text = String::from_utf16_lossy(
            &bytes[20..]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>(),
        );
        assert!(text.contains("报告.pdf"));
        assert!(!text.contains(r"\\?\"));
    }

    #[test]
    fn preferred_drop_effect_is_copy_only() {
        assert_eq!(drag_out::PREFERRED_DROP_EFFECT, 1);
    }

    #[test]
    fn drag_of_more_than_twenty_fails_as_a_whole() {
        let root = scratch("dragcap");
        let store = ShelfStore::open(root.join("app"));
        let mut ids = Vec::new();
        for index in 0..21 {
            let file = root.join(format!("d{index}.txt"));
            fs::write(&file, b"x").unwrap();
            ids.push(store.add_paths(&[file])[0].id.clone().unwrap());
        }
        let error = store.paths_for_drag(&ids).unwrap_err();
        assert!(error.contains("20"));
        assert_eq!(store.list().items.len(), 21);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_drag_id_fails_the_whole_drag() {
        let root = scratch("dragmiss");
        let store = ShelfStore::open(root.join("app"));
        let file = root.join("one.txt");
        fs::write(&file, b"x").unwrap();
        let id = store.add_paths(&[file])[0].id.clone().unwrap();
        let error = store.paths_for_drag(&[id, "missing".into()]).unwrap_err();
        assert!(error.contains("找不到"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn drag_skips_items_whose_path_vanished() {
        let root = scratch("dragvanish");
        let store = ShelfStore::open(root.join("app"));
        let keep = root.join("keep.txt");
        let gone = root.join("gone.txt");
        fs::write(&keep, b"k").unwrap();
        fs::write(&gone, b"g").unwrap();
        let keep_id = store.add_paths(&[keep.clone()])[0].id.clone().unwrap();
        let gone_id = store.add_paths(&[gone.clone()])[0].id.clone().unwrap();
        // 清单里的 missing 标记可能过期：文件在窗口开着时被删，拖出要以当前磁盘状态为准。
        fs::remove_file(&gone).unwrap();
        let paths = store.paths_for_drag(&[keep_id, gone_id]).unwrap();
        assert_eq!(paths.len(), 1);
        assert!(paths[0]
            .to_string_lossy()
            .to_lowercase()
            .ends_with("keep.txt"));
        assert_eq!(
            store.list().items.len(),
            2,
            "失效条目仍留在清单里，不因拖出被删"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn drag_of_only_vanished_paths_fails_with_the_name() {
        let root = scratch("dragallgone");
        let store = ShelfStore::open(root.join("app"));
        let file = root.join("gone.txt");
        fs::write(&file, b"g").unwrap();
        let id = store.add_paths(&[file.clone()])[0].id.clone().unwrap();
        fs::remove_file(&file).unwrap();
        let error = store.paths_for_drag(&[id]).unwrap_err();
        assert!(error.contains("gone.txt") && error.contains("找不到了"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_owned_copy_does_not_block_a_reused_temp_name() {
        let root = scratch("stale");
        let store = ShelfStore::open(root.join("app"));
        let source = std::env::temp_dir().join(format!("shelf-reuse-{}.txt", std::process::id()));
        fs::write(&source, b"a").unwrap();
        assert_eq!(
            store.add_paths(&[source.clone()])[0].status,
            AddStatus::Added
        );
        let owned = store.list().items[0].path.clone();
        fs::remove_file(&owned).unwrap();
        fs::write(&source, b"b").unwrap();
        let second = store.add_paths(&[source.clone()]);
        assert_eq!(second[0].status, AddStatus::Added);
        assert_eq!(store.list().items.len(), 2);
        let _ = fs::remove_file(&source);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn junction_files_dir_refuses_delete() {
        let root = scratch("junction");
        let real = root.join("real");
        let link = root.join("app").join("shelf").join("files");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        let sentinel = real.join("sentinel.txt");
        fs::write(&sentinel, b"keep").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !made {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let store = ShelfStore::open(root.join("app"));
        // 直接塞一条 owned，绕过加入规则，模拟清单被改过。
        {
            let mut data = store.lock();
            data.items.push(ShelfItem {
                id: "shelf-x".into(),
                kind: ShelfKind::Owned,
                name: "sentinel.txt".into(),
                path: link.join("sentinel.txt").display().to_string(),
                source_path: None,
                is_dir: false,
                size: Some(4),
                added_at: Utc::now().to_rfc3339(),
            });
        }
        let error = store.remove(&["shelf-x".into()]).unwrap_err();
        assert!(error.contains("重定向"));
        assert!(sentinel.exists());
        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn junction_files_dir_refuses_copy() {
        let root = scratch("junction-copy");
        let real = root.join("real");
        let link = root.join("app").join("shelf").join("files");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        let sentinel = real.join("sentinel.txt");
        fs::write(&sentinel, b"keep").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !made {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let store = ShelfStore::open(root.join("app"));
        let source =
            std::env::temp_dir().join(format!("shelf-junction-{}.txt", std::process::id()));
        fs::write(&source, b"temp").unwrap();
        let results = store.add_paths(&[source.clone()]);
        assert_eq!(results[0].status, AddStatus::Rejected);
        assert!(results[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("重定向"));
        let names: Vec<_> = fs::read_dir(&real)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("sentinel.txt")]);
        let _ = fs::remove_file(&source);
        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(&root);
    }

    /// 迁移/换用户目录后仍指向旧位置的 owned 副本：文件不归我们管，不能删，
    /// 但清单行必须能移除；否则这一行永远删不掉，清空也会被它卡住。
    #[test]
    fn owned_copy_outside_the_shelf_dir_is_removed_from_the_list_only() {
        let root = scratch("partial-delete");
        let store = ShelfStore::open(root.join("app"));
        let files = root.join("app").join("shelf").join("files");
        let good = files.join("good.txt");
        fs::write(&good, b"keep").unwrap();
        let outside = root.join("outside.txt");
        fs::write(&outside, b"no").unwrap();
        {
            let mut data = store.lock();
            data.items.push(ShelfItem {
                id: "good".into(),
                kind: ShelfKind::Owned,
                name: "good.txt".into(),
                path: good.display().to_string(),
                source_path: None,
                is_dir: false,
                size: Some(4),
                added_at: Utc::now().to_rfc3339(),
            });
            data.items.push(ShelfItem {
                id: "bad".into(),
                kind: ShelfKind::Owned,
                name: "outside.txt".into(),
                path: outside.display().to_string(),
                source_path: None,
                is_dir: false,
                size: Some(2),
                added_at: Utc::now().to_rfc3339(),
            });
        }
        store.remove(&["good".into(), "bad".into()]).unwrap();
        assert!(!good.exists(), "在册副本照常删除");
        assert!(outside.exists(), "暂存目录之外的文件一律不删");
        assert!(store.list().items.is_empty());
        assert!(store
            .list()
            .notice
            .as_deref()
            .unwrap_or("")
            .contains("只移除了清单记录"));
        let _ = fs::remove_dir_all(&root);
    }

    /// 暂存目录里的子路径属于可疑路径：整批作废，连前面合法的副本也不删。
    #[test]
    fn owned_copy_in_a_subdirectory_aborts_the_batch() {
        let root = scratch("subdir-delete");
        let store = ShelfStore::open(root.join("app"));
        let files = root.join("app").join("shelf").join("files");
        let good = files.join("good.txt");
        fs::write(&good, b"keep").unwrap();
        let sub = files.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let nested = sub.join("nested.txt");
        fs::write(&nested, b"no").unwrap();
        {
            let mut data = store.lock();
            for (id, path, name) in [
                ("good", good.clone(), "good.txt"),
                ("nested", nested.clone(), "nested.txt"),
            ] {
                data.items.push(ShelfItem {
                    id: id.into(),
                    kind: ShelfKind::Owned,
                    name: name.into(),
                    path: path.display().to_string(),
                    source_path: None,
                    is_dir: false,
                    size: Some(2),
                    added_at: Utc::now().to_rfc3339(),
                });
            }
        }
        let error = store.remove(&["good".into(), "nested".into()]).unwrap_err();
        assert!(error.contains("不在暂存目录"));
        assert!(good.exists(), "整批作废时前面的副本也不能删");
        assert!(nested.exists());
        assert_eq!(store.list().items.len(), 2);
        let _ = fs::remove_dir_all(&root);
    }
}
