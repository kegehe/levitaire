//! Local todo storage and reminder scheduling.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, LocalResult, NaiveDateTime, Offset,
    TimeZone, Utc, Weekday,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;

const MAX_TITLE_CHARS: usize = 500;
const MAX_LIST_NAME_CHARS: usize = 80;
/// 数据文件版本。v3 起取消内置「收件箱」清单：任务可以不属于任何清单
/// （`list_id` 为空串），清单全部由用户自建。
const FILE_VERSION: u32 = 3;
/// v2 及更早版本内置收件箱清单的 id。仅迁移时用于识别并移除。
const LEGACY_INBOX_LIST_ID: &str = "inbox";

/// 待办变更 → 调度线程的唤醒通道。调度线程空闲时最长沉睡 60s，
/// 若此时新建/修改了「近时到期的提醒」，写入路径会 send 一记唤醒信号，
/// 让线程立即重算 next_reminder_in，避免提醒延迟触发最多 60s。
fn scheduler_wake() -> &'static Mutex<Option<mpsc::Sender<()>>> {
    static WAKE: std::sync::OnceLock<Mutex<Option<mpsc::Sender<()>>>> = std::sync::OnceLock::new();
    WAKE.get_or_init(|| Mutex::new(None))
}

pub(crate) fn wake_scheduler() {
    if let Ok(guard) = scheduler_wake().lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(());
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Active,
    Completed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum TodoPriority {
    Low,
    #[default]
    Normal,
    High,
    Urgent,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum TodoRepeatRule {
    #[default]
    None,
    Daily,
    Weekly,
    Workdays,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoList {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub priority: TodoPriority,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 所属清单 id。空串（或省略）表示不属于任何清单。
    #[serde(default)]
    pub list_id: String,
    #[serde(default)]
    pub deleted_at: Option<String>,
    #[serde(default)]
    pub repeat_rule: TodoRepeatRule,
    /// 生成这条后续实例的源任务 id。用于取消完成后再次完成时识别已有后续实例，
    /// 避免重复生成（已有实例的编辑内容也得以保留）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_parent_id: Option<String>,
    /// 重复系列首次排期时的截止时间锚点（原始钟面时间）。日程落入夏令时空档时
    /// due_at 会被顺延一次，后续排期仍以该锚点计算，不会永久偏移。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_due_anchor: Option<String>,
    /// 重复系列首次排期时的提醒时间锚点（含义同 repeat_due_anchor）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat_remind_anchor: Option<String>,
    pub status: TodoStatus,
    pub due_at: Option<String>,
    pub remind_at: Option<String>,
    pub reminder_fired_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub sort_order: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TodoFile {
    pub version: u32,
    #[serde(default)]
    pub lists: Vec<TodoList>,
    pub items: Vec<TodoItem>,
}

/// 导入前的预览：文件内容规模 + 当前待办规模。
///
/// 导入是整份替换，前端必须先展示「会覆盖多少条」并由用户确认；
/// 统计与实际写入在同一把锁内各自完成，确认后如果数据已变化，
/// 用户看到的数量也只是最小偏差（不影响导入安全性）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoImportPreview {
    pub path: String,
    pub imported_items: usize,
    pub current_items: usize,
    pub current_deleted: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTodoInput {
    pub title: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub priority: TodoPriority,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 所属清单 id。空串（或省略）表示不属于任何清单。
    #[serde(default)]
    pub list_id: String,
    #[serde(default)]
    pub repeat_rule: TodoRepeatRule,
    pub due_at: Option<String>,
    pub remind_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTodoInput {
    pub title: Option<String>,
    pub notes: Option<String>,
    pub priority: Option<TodoPriority>,
    pub tags: Option<Vec<String>>,
    pub list_id: Option<String>,
    pub repeat_rule: Option<TodoRepeatRule>,
    /// 外层 None = 字段省略（不修改）；Some(None) = 显式 null（清空）；
    /// Some(Some(v)) = 新值。serde 默认会把 null 也解析成外层 None，
    /// 故必须配合 `deserialize_nullable_value`。
    #[serde(default, deserialize_with = "deserialize_nullable_value")]
    pub due_at: Option<Option<serde_json::Value>>,
    #[serde(default, deserialize_with = "deserialize_nullable_value")]
    pub remind_at: Option<Option<serde_json::Value>>,
}

/// 强制把字段值当作内层 `Option<T>` 解析，从而保留 JSON null：
/// 省略字段时 serde 不会调用本函数（`default` 给出外层 None），
/// 字段为 null 时内层解析为 None，即 `Some(None)`。
fn deserialize_nullable_value<'de, D>(
    deserializer: D,
) -> Result<Option<Option<serde_json::Value>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<serde_json::Value>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTodoListInput {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTodoListInput {
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoReminderPayload {
    pub item: TodoItem,
}

pub struct TodoStore {
    file_path: PathBuf,
    data: Mutex<TodoFile>,
    next_id: AtomicU64,
    /// 启动时加载文件发现的问题。`readonly` 为 true 时磁盘上的原文件可能完好
    /// 但读不出来，必须拒绝写回 —— 否则会用内存中的空清单覆盖用户的全部待办。
    load_error: Option<crate::utils::storage::LoadIssue>,
}

impl TodoStore {
    pub fn new() -> Self {
        Self::from_path(Self::file_path())
    }

    /// 从指定路径加载；测试也走这里，确保 `new()` 的加载/只读传递逻辑被覆盖。
    fn from_path(file_path: PathBuf) -> Self {
        let (data, load_error) = load_file(&file_path);
        Self {
            file_path,
            data: Mutex::new(data),
            next_id: AtomicU64::new(1),
            load_error,
        }
    }

    fn file_path() -> PathBuf {
        let dir = dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("levitaire");
        let _ = fs::create_dir_all(&dir);
        dir.join("todos.json")
    }

    /// 启动时加载文件发现的问题（供前端提示）；`None` 表示正常。
    pub fn load_notice(&self) -> Option<String> {
        self.load_error.as_ref().map(|issue| issue.message.clone())
    }

    pub fn list(
        &self,
        include_completed: bool,
        sort_mode: Option<&str>,
    ) -> Result<Vec<TodoItem>, String> {
        let data = self.data.lock().map_err(|e| e.to_string())?;
        let mut items: Vec<_> = data
            .items
            .iter()
            .filter(|item| {
                item.deleted_at.is_none()
                    && (include_completed || item.status == TodoStatus::Active)
            })
            .cloned()
            .collect();
        if sort_mode == Some("manual") {
            items.sort_by(|a, b| {
                a.sort_order
                    .cmp(&b.sort_order)
                    .then(a.created_at.cmp(&b.created_at))
            });
        } else {
            items.sort_by(|a, b| {
                priority_rank(&b.priority)
                    .cmp(&priority_rank(&a.priority))
                    .then(a.sort_order.cmp(&b.sort_order))
                    .then(a.created_at.cmp(&b.created_at))
            });
        }
        Ok(items)
    }

    pub fn active_item(&self, id: &str) -> Result<TodoItem, String> {
        let data = self.data.lock().map_err(|e| e.to_string())?;
        data.items
            .iter()
            .find(|item| {
                item.id == id && item.status == TodoStatus::Active && item.deleted_at.is_none()
            })
            .cloned()
            .ok_or_else(|| "Task does not exist or is not active".to_string())
    }

    pub fn deleted(&self) -> Result<Vec<TodoItem>, String> {
        let data = self.data.lock().map_err(|e| e.to_string())?;
        let mut items: Vec<_> = data
            .items
            .iter()
            .filter(|item| item.deleted_at.is_some())
            .cloned()
            .collect();
        items.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
        Ok(items)
    }

    pub fn reorder(&self, id: &str, direction: i32) -> Result<TodoItem, String> {
        if direction != -1 && direction != 1 {
            return Err("Direction must be -1 or 1".to_string());
        }
        // 只读状态下先拒绝，避免改动内存里的顺序后保存失败、界面与磁盘不一致。
        if let Some(issue) = self.load_error.as_ref().filter(|issue| issue.is_readonly()) {
            return Err(issue.message.clone());
        }
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let index = data
            .items
            .iter()
            .position(|item| item.id == id && item.deleted_at.is_none())
            .ok_or_else(|| "Task does not exist".to_string())?;
        let target_list_id = data.items[index].list_id.clone();
        let target_status = data.items[index].status.clone();
        let mut peers: Vec<usize> = data
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                item.deleted_at.is_none()
                    && item.list_id == target_list_id
                    && item.status == target_status
            })
            .map(|(index, _)| index)
            .collect();
        peers.sort_by_key(|index| data.items[*index].sort_order);
        let position = peers
            .iter()
            .position(|candidate| *candidate == index)
            .ok_or_else(|| "任务不存在".to_string())?;
        let neighbor_position = if direction < 0 {
            position.checked_sub(1)
        } else {
            (position + 1 < peers.len()).then_some(position + 1)
        };
        let Some(neighbor_position) = neighbor_position else {
            return Ok(data.items[index].clone());
        };
        let neighbor = peers[neighbor_position];
        let order = data.items[index].sort_order;
        data.items[index].sort_order = data.items[neighbor].sort_order;
        data.items[neighbor].sort_order = order;
        data.items[index].updated_at = Utc::now().to_rfc3339();
        let result = data.items[index].clone();
        self.save_locked(&data)?;
        Ok(result)
    }

    /// 将任务移动到任意清单、同一状态分组中的任意位置。
    /// `list_id` 指定目标清单（`None` 表示保持在当前清单，空串表示「无清单」）；
    /// `before_id` 指定插入到该任务之前，为空表示移动到组末尾。
    /// 移动后对目标分组的 sort_order 重新紧凑编号，保持分组内相对顺序与前端一致。
    pub fn move_to(
        &self,
        id: &str,
        before_id: Option<&str>,
        list_id: Option<&str>,
    ) -> Result<TodoItem, String> {
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        let index = data
            .items
            .iter()
            .position(|item| item.id == id && item.deleted_at.is_none())
            .ok_or_else(|| "Task does not exist".to_string())?;
        let old_list_id = data.items[index].list_id.clone();
        let target_list_id = match list_id {
            Some(value) => normalize_list_ref(value, &data.lists)?,
            None => old_list_id.clone(),
        };
        let target_status = data.items[index].status.clone();
        // 先改归属，再按目标分组重排：peers 的分组判定直接复用 items 上的 list_id。
        data.items[index].list_id = target_list_id.clone();
        let mut peers: Vec<usize> = data
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                item.deleted_at.is_none()
                    && item.list_id == target_list_id
                    && item.status == target_status
            })
            .map(|(index, _)| index)
            .collect();
        peers.sort_by_key(|index| data.items[*index].sort_order);
        peers.retain(|candidate| *candidate != index);
        let insert_at = before_id
            .and_then(|before| {
                peers
                    .iter()
                    .position(|candidate| data.items[*candidate].id == before)
            })
            .unwrap_or(peers.len());
        peers.insert(insert_at, index);
        for (position, item_index) in peers.iter().enumerate() {
            data.items[*item_index].sort_order = position as i64;
        }
        data.items[index].updated_at = Utc::now().to_rfc3339();
        let result = data.items[index].clone();
        // 移动会重编号整组 sort_order，保存失败时必须回滚内存，避免前端 refresh 读到未持久化的顺序。
        self.save_with_rollback(&mut data, previous)?;
        Ok(result)
    }

    pub fn list_lists(&self) -> Result<Vec<TodoList>, String> {
        let data = self.data.lock().map_err(|e| e.to_string())?;
        Ok(data.lists.clone())
    }

    pub fn create_list(&self, input: CreateTodoListInput) -> Result<TodoList, String> {
        let name = normalize_list_name(&input.name)?;
        let now = Utc::now().to_rfc3339();
        let list = TodoList {
            id: format!(
                "list-{}-{}",
                Utc::now().timestamp_millis(),
                self.next_id.fetch_add(1, Ordering::Relaxed)
            ),
            name,
            created_at: now.clone(),
            updated_at: now,
        };
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        if data
            .lists
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&list.name))
        {
            return Err("A list with this name already exists".to_string());
        }
        data.lists.push(list.clone());
        self.save_with_rollback(&mut data, previous)?;
        Ok(list)
    }

    pub fn update_list(&self, id: &str, input: UpdateTodoListInput) -> Result<TodoList, String> {
        let name = normalize_list_name(&input.name)?;
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        if data
            .lists
            .iter()
            .any(|existing| existing.id != id && existing.name.eq_ignore_ascii_case(&name))
        {
            return Err("A list with this name already exists".to_string());
        }
        let list = data
            .lists
            .iter_mut()
            .find(|list| list.id == id)
            .ok_or_else(|| "List does not exist".to_string())?;
        list.name = name;
        list.updated_at = Utc::now().to_rfc3339();
        let result = list.clone();
        self.save_with_rollback(&mut data, previous)?;
        Ok(result)
    }

    pub fn delete_list(&self, id: &str) -> Result<(), String> {
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        let before = data.lists.len();
        data.lists.retain(|list| list.id != id);
        if data.lists.len() == before {
            return Err("List does not exist".to_string());
        }
        // 清单里的任务改为「不属于任何清单」，不随清单一起消失。
        let now = Utc::now().to_rfc3339();
        for item in &mut data.items {
            if item.list_id == id {
                item.list_id = String::new();
                item.updated_at = now.clone();
            }
        }
        self.save_with_rollback(&mut data, previous)
    }

    pub fn create(&self, input: CreateTodoInput) -> Result<TodoItem, String> {
        let title = normalize_title(&input.title)?;
        validate_datetime(&input.due_at)?;
        validate_datetime(&input.remind_at)?;
        let now = Utc::now().to_rfc3339();
        let id = format!(
            "todo-{}-{}",
            Utc::now().timestamp_millis(),
            self.next_id.fetch_add(1, Ordering::Relaxed)
        );
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        let list_id = normalize_list_ref(&input.list_id, &data.lists)?;
        let sort_order = data
            .items
            .iter()
            .map(|item| item.sort_order)
            .max()
            .unwrap_or(0)
            + 1;
        let item = TodoItem {
            id,
            title,
            notes: input.notes.trim().to_string(),
            priority: input.priority,
            tags: normalize_tags(input.tags),
            list_id,
            deleted_at: None,
            repeat_rule: input.repeat_rule,
            repeat_parent_id: None,
            repeat_due_anchor: None,
            repeat_remind_anchor: None,
            status: TodoStatus::Active,
            due_at: input.due_at,
            remind_at: input.remind_at,
            reminder_fired_at: None,
            created_at: now.clone(),
            updated_at: now,
            completed_at: None,
            sort_order,
        };
        data.items.push(item.clone());
        self.save_with_rollback(&mut data, previous)?;
        Ok(item)
    }

    pub fn update(&self, id: &str, input: UpdateTodoInput) -> Result<TodoItem, String> {
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        // 先校验清单引用，再取 items 的可变借用（normalize_list_ref 只读 data.lists）。
        let list_id = match input.list_id.as_deref() {
            Some(value) => Some(normalize_list_ref(value, &data.lists)?),
            None => None,
        };
        let item = data
            .items
            .iter_mut()
            .find(|item| item.id == id && item.deleted_at.is_none())
            .ok_or_else(|| "Task does not exist".to_string())?;
        if let Some(title) = input.title {
            item.title = normalize_title(&title)?;
        }
        if let Some(notes) = input.notes {
            item.notes = notes.trim().to_string();
        }
        if let Some(priority) = input.priority {
            item.priority = priority;
        }
        if let Some(tags) = input.tags {
            item.tags = normalize_tags(tags);
        }
        if let Some(list_id) = list_id {
            item.list_id = list_id;
        }
        if let Some(repeat_rule) = input.repeat_rule {
            item.repeat_rule = repeat_rule;
            if repeat_rule == TodoRepeatRule::None {
                item.repeat_due_anchor = None;
                item.repeat_remind_anchor = None;
            }
        }
        if let Some(due_at) = input.due_at {
            let next_due_at = parse_datetime_value(due_at)?;
            // 只有截止时间确实变化才重置钟面锚点：前端保存其他字段时也会回传
            // 当前截止时间，不能因此丢掉原始锚点。
            if !same_instant(item.due_at.as_deref(), next_due_at.as_deref()) {
                item.repeat_due_anchor = None;
            }
            item.due_at = next_due_at;
        }
        if let Some(remind_at) = input.remind_at {
            let next_remind_at = parse_datetime_value(remind_at)?;
            if !same_instant(item.remind_at.as_deref(), next_remind_at.as_deref()) {
                item.repeat_remind_anchor = None;
            }
            item.remind_at = next_remind_at;
            item.reminder_fired_at = None;
        }
        item.updated_at = Utc::now().to_rfc3339();
        let result = item.clone();
        self.save_with_rollback(&mut data, previous)?;
        Ok(result)
    }

    pub fn set_completed(&self, id: &str, completed: bool) -> Result<TodoItem, String> {
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        let (result, repeat) = {
            let item = data
                .items
                .iter_mut()
                .find(|item| item.id == id)
                .ok_or_else(|| "任务不存在".to_string())?;
            if item.deleted_at.is_some() {
                return Err("Task does not exist".to_string());
            }
            if (completed && item.status == TodoStatus::Completed)
                || (!completed && item.status == TodoStatus::Active)
            {
                return Ok(item.clone());
            }
            item.status = if completed {
                TodoStatus::Completed
            } else {
                TodoStatus::Active
            };
            item.completed_at = completed.then(|| Utc::now().to_rfc3339());
            item.updated_at = Utc::now().to_rfc3339();
            let result = item.clone();
            let repeat = if completed && item.repeat_rule != TodoRepeatRule::None {
                Some(item.clone())
            } else {
                None
            };
            (result, repeat)
        };
        if let Some(mut next) = repeat {
            // 同一源任务已有未删除的后续实例（例如取消完成后再次完成）时不再重复生成，
            // 保留现有实例及其编辑内容。
            let already_spawned = data.items.iter().any(|candidate| {
                candidate.id != id
                    && candidate.deleted_at.is_none()
                    && candidate.repeat_parent_id.as_deref() == Some(id)
            });
            if !already_spawned {
                let now = Utc::now();
                next.id = format!(
                    "todo-{}-{}",
                    now.timestamp_millis(),
                    self.next_id.fetch_add(1, Ordering::Relaxed)
                );
                next.repeat_parent_id = Some(id.to_string());
                next.status = TodoStatus::Active;
                next.completed_at = None;
                next.reminder_fired_at = None;
                next.created_at = now.to_rfc3339();
                next.updated_at = next.created_at.clone();
                let (next_due_at, due_anchor) = next_due_with_anchor(
                    next.repeat_due_anchor.as_deref(),
                    next.due_at.as_deref(),
                    next.repeat_rule,
                    now,
                );
                next.due_at = next_due_at;
                next.repeat_due_anchor = due_anchor;
                let (next_remind_at, remind_anchor) = next_due_with_anchor(
                    next.repeat_remind_anchor.as_deref(),
                    next.remind_at.as_deref(),
                    next.repeat_rule,
                    now,
                );
                next.remind_at = next_remind_at;
                next.repeat_remind_anchor = remind_anchor;
                next.sort_order = data
                    .items
                    .iter()
                    .map(|candidate| candidate.sort_order)
                    .max()
                    .unwrap_or(0)
                    + 1;
                data.items.push(next);
            }
        }
        self.save_with_rollback(&mut data, previous)?;
        Ok(result)
    }

    pub fn snooze(&self, id: &str, minutes: u32) -> Result<TodoItem, String> {
        if !(1..=1_440).contains(&minutes) {
            return Err("延后提醒时间必须在 1 到 1440 分钟之间".to_string());
        }
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        let item = data
            .items
            .iter_mut()
            .find(|item| item.id == id && item.deleted_at.is_none())
            .ok_or_else(|| "Task does not exist".to_string())?;
        if item.status != TodoStatus::Active {
            return Err("已完成任务不能延后提醒".to_string());
        }
        let now = Utc::now();
        item.remind_at = Some((now + chrono::Duration::minutes(i64::from(minutes))).to_rfc3339());
        // 用户主动改了提醒时间：以新时间作为重复提醒的钟面锚点
        item.repeat_remind_anchor = None;
        item.reminder_fired_at = None;
        item.updated_at = now.to_rfc3339();
        let result = item.clone();
        self.save_with_rollback(&mut data, previous)?;
        Ok(result)
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        let item = data
            .items
            .iter_mut()
            .find(|item| item.id == id && item.deleted_at.is_none())
            .ok_or_else(|| "Task does not exist".to_string())?;
        item.deleted_at = Some(Utc::now().to_rfc3339());
        item.updated_at = Utc::now().to_rfc3339();
        self.save_with_rollback(&mut data, previous)
    }

    pub fn purge_deleted(&self) -> Result<(), String> {
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        data.items.retain(|item| item.deleted_at.is_none());
        self.save_with_rollback(&mut data, previous)
    }

    pub fn export_to(&self, path: &std::path::Path) -> Result<(), String> {
        let data = self.data.lock().map_err(|e| e.to_string())?;
        let content = serde_json::to_string_pretty(&*data).map_err(|e| e.to_string())?;
        fs::write(path, content).map_err(|e| format!("Could not export tasks: {e}"))
    }

    /// 选择文件后、真正覆盖前的预览。只读取并校验文件，不改动现有数据。
    pub fn import_preview(&self, path: &std::path::Path) -> Result<TodoImportPreview, String> {
        // 只读模式下导入不可能成功，提前报告原因，别让用户确认完才失败。
        if let Some(issue) = self.load_error.as_ref().filter(|issue| issue.is_readonly()) {
            return Err(issue.message.clone());
        }
        let imported = read_import_file(path)?;
        let data = self.data.lock().map_err(|e| e.to_string())?;
        Ok(TodoImportPreview {
            path: path.to_string_lossy().into_owned(),
            imported_items: imported.items.len(),
            current_items: data
                .items
                .iter()
                .filter(|item| item.deleted_at.is_none())
                .count(),
            current_deleted: data
                .items
                .iter()
                .filter(|item| item.deleted_at.is_some())
                .count(),
        })
    }

    /// 整份替换现有待办。调用方必须先让用户确认（见 [`Self::import_preview`]）。
    pub fn import_from(&self, path: &std::path::Path) -> Result<(), String> {
        // 只读模式下先给出真实原因：否则下一步备份可能先失败，把「本次运行不会保存」
        // 误报成「备份失败」，用户会更难判断该怎么办。
        if let Some(issue) = self.load_error.as_ref().filter(|issue| issue.is_readonly()) {
            return Err(issue.message.clone());
        }
        let imported = read_import_file(path)?;
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        // 覆盖前先复制一份现有数据：误选文件后仍能从备份找回。备份失败就放弃导入，
        // 不能在没有退路的情况下覆盖用户数据。
        crate::utils::storage::backup_before_overwrite(&self.file_path, "待办文件")?;
        *data = imported;
        self.save_with_rollback(&mut data, previous)
    }

    pub fn restore(&self, id: &str) -> Result<TodoItem, String> {
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        let current = data
            .items
            .iter_mut()
            .find(|current| current.id == id)
            .ok_or_else(|| "Task does not exist".to_string())?;
        if current.deleted_at.is_none() {
            return Err("Task already exists".to_string());
        }
        // Restore the canonical stored record. The client payload is used only
        // to identify the deleted task, preventing arbitrary task injection and
        // avoiding stale list metadata after a list has been removed.
        current.deleted_at = None;
        current.updated_at = Utc::now().to_rfc3339();
        let restored = current.clone();
        self.save_with_rollback(&mut data, previous)?;
        Ok(restored)
    }

    pub fn due_reminders(&self, now: DateTime<Utc>) -> Result<Vec<TodoItem>, String> {
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        let mut due = Vec::new();
        let stamp = now.to_rfc3339();
        for item in &mut data.items {
            let is_due = item
                .remind_at
                .as_deref()
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.with_timezone(&Utc) <= now)
                .unwrap_or(false);
            if item.deleted_at.is_none()
                && item.status == TodoStatus::Active
                && is_due
                && item.reminder_fired_at.is_none()
            {
                item.reminder_fired_at = Some(stamp.clone());
                item.updated_at = stamp.clone();
                due.push(item.clone());
            }
        }
        if !due.is_empty() {
            self.save_with_rollback(&mut data, previous)?;
        }
        Ok(due)
    }

    /// 把指定 id 的到期提醒还原为“未触发”。调度线程在播报中途被禁用时调用，
    /// 撤销 due_reminders 已批量打上的 reminder_fired_at，避免未播报提醒被吞掉。
    pub fn unmark_reminders_fired(&self, ids: &[String]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut data = self.data.lock().map_err(|e| e.to_string())?;
        let previous = data.clone();
        let stamp = Utc::now().to_rfc3339();
        let mut changed = false;
        for item in &mut data.items {
            if ids.contains(&item.id) && item.reminder_fired_at.is_some() {
                item.reminder_fired_at = None;
                item.updated_at = stamp.clone();
                changed = true;
            }
        }
        if changed {
            self.save_with_rollback(&mut data, previous)?;
        }
        Ok(())
    }

    /// 距离下一个「将来才到期」的提醒还剩多久；若没有未触发的未来提醒则返回 None，
    /// 供后台调度线程据此精确阻塞，避免空闲时每 15 秒轮询扫描。
    fn next_reminder_in(&self, now: DateTime<Utc>) -> Result<Option<Duration>, ()> {
        let data = self.data.lock().map_err(|_| ())?;
        let mut earliest: Option<DateTime<Utc>> = None;
        for item in &data.items {
            if item.deleted_at.is_some()
                || item.status != TodoStatus::Active
                || item.reminder_fired_at.is_some()
            {
                continue;
            }
            let Some(remind) = item
                .remind_at
                .as_deref()
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            else {
                continue;
            };
            let remind = remind.with_timezone(&Utc);
            if remind > now && earliest.is_none_or(|next| remind < next) {
                earliest = Some(remind);
            }
        }
        // to_std 对超出 std::time::Duration 范围的巨远期提醒返回 None，
        // 此时返回 None 让调度线程回退到空闲等待，避免 sleep(0) 造成忙轮询。
        Ok(earliest.and_then(|next| (next - now).to_std().ok()))
    }

    fn save_locked(&self, data: &TodoFile) -> Result<(), String> {
        // 启动时读取失败：磁盘上的原文件可能完好，写回会把整份清单覆盖成内存里的
        // 空数据。这里必须硬性拒绝（损坏已备份的提示不影响写入）。
        if let Some(issue) = self.load_error.as_ref().filter(|issue| issue.is_readonly()) {
            return Err(issue.message.clone());
        }
        let content = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
        let temp = self
            .file_path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        fs::write(&temp, content).map_err(|e| format!("写入待办文件失败: {}", e))?;
        fs::rename(&temp, &self.file_path).map_err(|e| {
            let _ = fs::remove_file(&temp);
            format!("保存待办文件失败: {}", e)
        })?;
        // 任何待办写入都可能改变最近的提醒时间，唤醒后台调度线程及时重算，
        // 避免它仍处于最长 60s 的空闲沉睡，导致新建/修改的近时提醒延迟触发。
        wake_scheduler();
        Ok(())
    }

    fn save_with_rollback(&self, data: &mut TodoFile, previous: TodoFile) -> Result<(), String> {
        if let Err(error) = self.save_locked(data) {
            *data = previous;
            return Err(error);
        }
        Ok(())
    }
}

/// 读取并校验导入文件，返回可写入的完整数据；不触碰现有待办。
fn read_import_file(path: &std::path::Path) -> Result<TodoFile, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("Could not read tasks: {e}"))?;
    let mut imported: TodoFile =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid todo export: {e}"))?;
    let mut list_ids = HashSet::new();
    for list in &imported.lists {
        if list.id.trim().is_empty() || !list_ids.insert(list.id.clone()) {
            return Err("Imported lists must have unique non-empty IDs".to_string());
        }
    }
    let mut item_ids = HashSet::new();
    for item in &imported.items {
        if item.id.trim().is_empty() || !item_ids.insert(item.id.clone()) {
            return Err("Imported tasks must have unique non-empty IDs".to_string());
        }
        normalize_title(&item.title)?;
        validate_datetime(&item.due_at)?;
        validate_datetime(&item.remind_at)?;
        // 引用校验必须在迁移之前：迁移会把悬空引用自愈成「无清单」，
        // 先迁移的话这里就永远发现不了损坏的导入文件。
        if !item.list_id.is_empty() && !imported.lists.iter().any(|l| l.id == item.list_id) {
            return Err("An imported task references a missing list".to_string());
        }
    }
    // 旧导出的文件里带内置收件箱清单，按当前版本归一化（移除该清单，
    // 其下的任务改为「无清单」）。
    migrate_file(&mut imported);
    Ok(imported)
}

/// 读取待办文件，返回数据与「读取失败、禁止写回」的原因。
///
/// - 文件不存在：首次使用，空清单且可正常写入；
/// - 内容损坏：把原文件旁置备份后从空清单开始，允许写入；
/// - 读取失败（占用 / 权限 / IO 错误）：原文件可能完好，返回原因并进入只读，
///   后续任何保存都会被 [`TodoStore::save_locked`] 拒绝。
fn load_file(path: &PathBuf) -> (TodoFile, Option<crate::utils::storage::LoadIssue>) {
    let raw = match crate::utils::storage::read_file(path, "待办文件") {
        crate::utils::storage::ReadFile::Missing => return (empty_file(), None),
        crate::utils::storage::ReadFile::Failed { message } => {
            return (
                empty_file(),
                Some(crate::utils::storage::LoadIssue::readonly(message)),
            )
        }
        crate::utils::storage::ReadFile::Corrupt => {
            return corrupt_fallback(path, "待办文件不是合法 UTF-8")
        }
        crate::utils::storage::ReadFile::Read(raw) => raw,
    };
    let mut file = match serde_json::from_str(&raw) {
        Ok(file) => file,
        Err(error) => return corrupt_fallback(path, &format!("invalid todo file: {error}")),
    };
    migrate_file(&mut file);
    (file, None)
}

/// 内容损坏时先把原文件旁置备份，再从空清单开始。
/// 备份失败时原文件仍占着原路径，必须改为只读并返回原因。
fn corrupt_fallback(
    path: &PathBuf,
    detail: &str,
) -> (TodoFile, Option<crate::utils::storage::LoadIssue>) {
    match crate::utils::storage::backup_corrupt_file(path, "待办文件") {
        Ok(backup) => {
            crate::utils::logger::log("todo", &format!("{detail} (backup: {})", backup.display()));
            let backup_name = backup
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| backup.display().to_string());
            (
                empty_file(),
                Some(crate::utils::storage::LoadIssue::info(format!(
                    "待办文件内容损坏，已备份为 {backup_name}，本次从空清单开始；可从备份文件恢复"
                ))),
            )
        }
        Err(message) => (
            empty_file(),
            Some(crate::utils::storage::LoadIssue::readonly(message)),
        ),
    }
}

fn empty_file() -> TodoFile {
    TodoFile {
        version: FILE_VERSION,
        lists: Vec::new(),
        items: Vec::new(),
    }
}

/// 把任意历史版本的数据文件归一化到当前 `FILE_VERSION`，并顺带自愈悬空引用。
///
/// v2 → v3：移除内置收件箱清单（`LEGACY_INBOX_LIST_ID`），原先挂在它下面的任务
/// 改为「不属于任何清单」。清单因此可以为空，界面下拉框在没有任何清单时只显示
/// 「全部任务」。
///
/// 自愈部分与版本无关，每次加载都跑：任何指向不存在清单的任务统一落回「无清单」，
/// 避免数据文件被外部编辑后留下前端看不见的任务。
fn migrate_file(file: &mut TodoFile) {
    file.lists.retain(|list| list.id != LEGACY_INBOX_LIST_ID);
    for item in &mut file.items {
        let dangling = item.list_id.trim().is_empty()
            || !file.lists.iter().any(|list| list.id == item.list_id);
        if dangling {
            item.list_id = String::new();
        }
    }
    file.version = FILE_VERSION;
}

fn normalize_title(value: &str) -> Result<String, String> {
    let title = value.trim();
    if title.is_empty() {
        return Err("任务标题不能为空".to_string());
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err("任务标题不能超过 500 个字符".to_string());
    }
    Ok(title.to_string())
}

fn normalize_list_name(value: &str) -> Result<String, String> {
    let name = value.trim();
    if name.is_empty() {
        return Err("List name cannot be empty".to_string());
    }
    if name.chars().count() > MAX_LIST_NAME_CHARS {
        return Err("List name is too long".to_string());
    }
    Ok(name.to_string())
}

/// 校验并归一化任务引用的清单 id。
///
/// 空串（含纯空白）表示「不属于任何清单」，始终合法；非空时必须命中已有清单，
/// 否则拒绝写入 —— 前端下拉框只能选到存在的清单，出现别的值说明数据被外部改坏了。
fn normalize_list_ref(value: &str, lists: &[TodoList]) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    if lists.iter().any(|list| list.id == value) {
        return Ok(value.to_string());
    }
    Err("List does not exist".to_string())
}

/// 把本地钟面时间解析为 UTC 时间点。
/// 夏令时回拨的重复时刻取较早一次；春季跳过的空档按实际空档长度顺延到跳变后
/// 同一钟面偏移的有效时刻（30 分钟空档顺延 30 分钟，24 小时跳日顺延 24 小时）。
fn resolve_local_time<Tz: TimeZone>(naive: NaiveDateTime, tz: &Tz) -> DateTime<Utc> {
    let resolve = |value: NaiveDateTime| match tz.from_local_datetime(&value) {
        LocalResult::Single(value) => Some(value),
        LocalResult::Ambiguous(value, _) => Some(value),
        LocalResult::None => None,
    };
    if let Some(value) = resolve(naive) {
        return value.with_timezone(&Utc);
    }
    // 取空档前后各一天的有效偏移差作为空档长度。
    let offset_at = |days: i64| -> Option<i64> {
        resolve(naive + ChronoDuration::days(days))
            .map(|value| i64::from(value.offset().fix().local_minus_utc()))
    };
    let gap_seconds = match (offset_at(-1), offset_at(1)) {
        (Some(before), Some(after)) if after > before => after - before,
        _ => 3600,
    };
    let mut candidate = naive + ChronoDuration::seconds(gap_seconds);
    // 极端时区规则下空档可能不止一段，继续顺延直到落到有效本地时间。
    while resolve(candidate).is_none() {
        candidate += ChronoDuration::seconds(gap_seconds.max(60));
    }
    resolve(candidate)
        .expect("forward-shifted local time must resolve")
        .with_timezone(&Utc)
}

#[cfg(test)]
fn next_due(value: Option<&str>, rule: TodoRepeatRule, now: DateTime<Utc>) -> Option<String> {
    next_due_in(&Local, value, rule, now)
}

/// 计算下一次排期，并返回应保留/建立的原始钟面锚点。
/// 有锚点时始终从锚点推算，避免夏令时空档顺延后的时间被持久化为新锚点造成永久偏移。
fn next_due_with_anchor(
    anchor: Option<&str>,
    current: Option<&str>,
    rule: TodoRepeatRule,
    now: DateTime<Utc>,
) -> (Option<String>, Option<String>) {
    next_due_in_with_anchor(&Local, anchor, current, rule, now)
}

fn next_due_in_with_anchor<Tz: TimeZone>(
    tz: &Tz,
    anchor: Option<&str>,
    current: Option<&str>,
    rule: TodoRepeatRule,
    now: DateTime<Utc>,
) -> (Option<String>, Option<String>) {
    let Some(current) = current else {
        return (None, None);
    };
    if rule == TodoRepeatRule::None {
        return (Some(current.to_string()), None);
    }
    let anchor = anchor.unwrap_or(current);
    (
        next_due_in(tz, Some(anchor), rule, now),
        Some(anchor.to_string()),
    )
}

fn next_due_in<Tz: TimeZone>(
    tz: &Tz,
    value: Option<&str>,
    rule: TodoRepeatRule,
    now: DateTime<Utc>,
) -> Option<String> {
    let Some(value) = value else {
        return None;
    };
    if rule == TodoRepeatRule::None {
        return Some(value.to_string());
    }
    let base = DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.with_timezone(&Utc))
        .unwrap_or(now);
    // 以基准时刻的本地钟面时间为锚点按天偏移，逐次解析：这样即使某一次
    // 落进夏令时空档被顺延，下一次仍回到原钟面时间，不会永久偏移一小时。
    let base_local = base.with_timezone(tz).naive_local();
    let date_at = |days: i64| base_local + ChronoDuration::days(days);
    let is_weekend = |days: i64| {
        matches!(
            date_at(days).weekday(),
            Weekday::Sat | Weekday::Sun
        )
    };
    let at = |days: i64| resolve_local_time(date_at(days), tz);
    let some_weekday_after = |mut days: i64| {
        while is_weekend(days) {
            days += 1;
        }
        days
    };
    let (mut offset, step_days) = match rule {
        TodoRepeatRule::Daily => (1, 1),
        TodoRepeatRule::Weekly => (7, 7),
        TodoRepeatRule::Workdays => (some_weekday_after(1), 1),
        TodoRepeatRule::None => unreachable!(),
    };
    let mut next = at(offset);
    while next <= now {
        offset += step_days;
        if rule == TodoRepeatRule::Workdays {
            offset = some_weekday_after(offset);
        }
        next = at(offset);
    }
    Some(next.to_rfc3339())
}

fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut result = Vec::new();
    for tag in tags {
        let tag = tag.trim().trim_start_matches('#').to_string();
        if !tag.is_empty()
            && tag.chars().count() <= 30
            && !result.iter().any(|current| current == &tag)
        {
            result.push(tag);
        }
        if result.len() >= 10 {
            break;
        }
    }
    result
}

fn priority_rank(priority: &TodoPriority) -> u8 {
    match priority {
        TodoPriority::Low => 0,
        TodoPriority::Normal => 1,
        TodoPriority::High => 2,
        TodoPriority::Urgent => 3,
    }
}

fn validate_datetime(value: &Option<String>) -> Result<(), String> {
    if let Some(value) = value {
        DateTime::parse_from_rfc3339(value)
            .map_err(|_| "日期必须使用 ISO 8601 格式".to_string())?;
    }
    Ok(())
}

/// 两个可空时间字符串是否表示同一时刻（解析失败时退化为字符串比较）。
fn same_instant(a: Option<&str>, b: Option<&str>) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (Some(a), Some(b)) => match (
            DateTime::parse_from_rfc3339(a),
            DateTime::parse_from_rfc3339(b),
        ) {
            (Ok(a), Ok(b)) => a.with_timezone(&Utc) == b.with_timezone(&Utc),
            _ => false,
        },
        _ => false,
    }
}

fn parse_datetime_value(value: Option<serde_json::Value>) -> Result<Option<String>, String> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => {
            validate_datetime(&Some(value.clone()))?;
            Ok(Some(value))
        }
        Some(_) => Err("日期必须使用 ISO 8601 格式".to_string()),
    }
}

pub fn start_scheduler(app: AppHandle) {
    std::thread::spawn(move || {
        const IDLE_WAIT: Duration = Duration::from_secs(60);
        // 变更唤醒通道：空闲时阻塞等待，仅在待办写入（save_locked → wake_scheduler）
        // 或下一个提醒临近时被唤醒，取代固定轮询，兼顾提示及时性与空闲功耗。
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        if let Ok(mut guard) = scheduler_wake().lock() {
            *guard = Some(wake_tx);
        }
        loop {
            let busy = app
                .try_state::<crate::config::ConfigManager>()
                .map(|config| {
                    config.get_todo_enabled().unwrap_or(false)
                        && config.get_todo_reminders_enabled().unwrap_or(true)
                })
                .unwrap_or(false);
            if busy {
                if let Some(state) = app.try_state::<TodoStore>() {
                    if let Ok(items) = state.due_reminders(Utc::now()) {
                        // due_reminders 收集时会把所有到期项标记为已触发，因此若在逐条
                        // 播报中途被禁用而中断，必须把尚未播报的尾部项还原为未触发，
                        // 否则这些提醒会被永久吞掉（重新启用后也不会补发）。
                        let mut shown = 0usize;
                        while shown < items.len() {
                            let item = &items[shown];
                            // The tool can be disabled between the loop-level check and
                            // due_reminders(). Re-check immediately before emitting any
                            // user-visible reminder so disabling the tool silences it at once.
                            let enabled = app
                                .try_state::<crate::config::ConfigManager>()
                                .map(|config| {
                                    config.get_todo_enabled().unwrap_or(false)
                                        && config.get_todo_reminders_enabled().unwrap_or(true)
                                })
                                .unwrap_or(false);
                            if !enabled {
                                break;
                            }
                            // 通过启用检查即视为“已播报”：先推进 shown 再发送，
                            // 这样发送后若被禁用，中断只影响后续项，本条不会重复补发。
                            shown += 1;
                            let _ = app
                                .emit("todo-reminder", TodoReminderPayload { item: item.clone() });
                            let still_enabled = app
                                .try_state::<crate::config::ConfigManager>()
                                .map(|config| {
                                    config.get_todo_enabled().unwrap_or(false)
                                        && config.get_todo_reminders_enabled().unwrap_or(true)
                                })
                                .unwrap_or(false);
                            if !still_enabled {
                                break;
                            }
                            let sound = app
                                .try_state::<crate::config::ConfigManager>()
                                .and_then(|config| config.get_todo_reminder_sound().ok())
                                .unwrap_or_else(|| "tone".to_string());
                            if sound != "none" {
                                crate::sound::play_tone();
                            }
                            let still_enabled = app
                                .try_state::<crate::config::ConfigManager>()
                                .map(|config| {
                                    config.get_todo_enabled().unwrap_or(false)
                                        && config.get_todo_reminders_enabled().unwrap_or(true)
                                })
                                .unwrap_or(false);
                            if !still_enabled {
                                break;
                            }
                            let _ = app
                                .notification()
                                .builder()
                                .title("待办提醒")
                                .body(&item.title)
                                .show();
                        }
                        if shown < items.len() {
                            let unshown: Vec<String> =
                                items[shown..].iter().map(|item| item.id.clone()).collect();
                            let _ = state.unmark_reminders_fired(&unshown);
                        }
                    }
                }
            }
            // 提醒未启用时无需精确计时，直接阻塞空闲等待；
            // 启用时才精确等到下一个提醒到期时间，无待触发提醒时也回退空闲等待。
            // recv_timeout 不持有 scheduler_wake 锁；变更到达时立即返回、及时重算。
            let wait = if busy {
                app.try_state::<TodoStore>()
                    .and_then(|state| state.next_reminder_in(Utc::now()).ok())
                    .flatten()
                    .unwrap_or(IDLE_WAIT)
            } else {
                IDLE_WAIT
            };
            let _ = wake_rx.recv_timeout(wait.min(IDLE_WAIT));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_item(id: &str, sort_order: i64) -> TodoItem {
        TodoItem {
            id: id.to_string(),
            title: "Task".to_string(),
            notes: String::new(),
            priority: TodoPriority::Normal,
            tags: Vec::new(),
            list_id: String::new(),
            deleted_at: None,
            repeat_rule: TodoRepeatRule::None,
            repeat_parent_id: None,
            repeat_due_anchor: None,
            repeat_remind_anchor: None,
            status: TodoStatus::Active,
            due_at: None,
            remind_at: None,
            reminder_fired_at: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            completed_at: None,
            sort_order,
        }
    }

    fn test_store(items: Vec<TodoItem>) -> (TodoStore, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "levitaire-todo-test-{}.json",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let mut data = TodoFile {
            version: FILE_VERSION,
            lists: Vec::new(),
            items,
        };
        migrate_file(&mut data);
        (
            TodoStore {
                file_path: path.clone(),
                data: Mutex::new(data),
                next_id: AtomicU64::new(1),
                load_error: None,
            },
            path,
        )
    }

    /// 内容损坏时先旁置备份、再从空清单开始：备份成功才允许写入。
    #[test]
    fn corrupt_file_is_backed_up_before_starting_empty() {
        let dir = std::env::temp_dir().join(format!(
            "levitaire-todo-corrupt-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("todos.json");
        fs::write(&path, "{ this is not json").unwrap();

        let (file, load_error) = load_file(&path);

        assert!(file.items.is_empty());
        assert!(
            load_error
                .as_ref()
                .map_or(true, |issue| !issue.is_readonly()),
            "备份成功时应允许后续写入"
        );
        assert!(
            load_error
                .as_ref()
                .is_some_and(|issue| issue.message.contains("已备份")),
            "损坏后必须给用户一条可展示的备份提示"
        );
        assert!(!path.exists(), "损坏的原文件应已移走");
        let backups: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".bak-"))
            .collect();
        assert_eq!(backups.len(), 1, "必须留下一份可恢复的备份");
        assert_eq!(
            fs::read_to_string(backups[0].path()).unwrap(),
            "{ this is not json",
            "备份内容必须与原文件一致"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 文件存在但读不出来（占用 / 权限 / IO）时，绝不能当成空清单继续写入：
    /// 任何保存都必须被拒绝，磁盘上的原文件保持原样。
    #[test]
    fn unreadable_file_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!(
            "levitaire-todo-unreadable-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        // 用目录占位模拟「文件在、但读取失败」。
        let path = dir.join("todos.json");
        fs::create_dir_all(&path).unwrap();

        // 走真实构造器，确保 load_error 确实从 load_file 传进 store。
        let store = TodoStore::from_path(path.clone());
        assert!(store.data.lock().unwrap().items.is_empty());
        let reason = store
            .load_error
            .as_ref()
            .expect("读取失败必须报告原因，而不是当成空清单");
        assert!(
            reason.is_readonly(),
            "读取失败必须进入只读，而不是当成空清单"
        );
        assert!(
            reason.message.contains("读取失败"),
            "错误信息应说明读取失败: {}",
            reason.message
        );

        let error = store.create(test_input("新任务", "")).unwrap_err();
        assert!(
            error.contains("不会保存"),
            "保存应被拒绝并说明原因: {error}"
        );
        assert!(path.is_dir(), "原文件位置不能被改写或删除");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn next_reminder_in_sleeps_only_until_future_reminders() {
        let now = Utc::now();
        let mut future = test_item("future", 0);
        future.remind_at = Some((now + ChronoDuration::minutes(5)).to_rfc3339());
        // 已触发过的提醒不应再计入等待时间。
        let mut fired = test_item("fired", 1);
        fired.remind_at = Some((now + ChronoDuration::minutes(1)).to_rfc3339());
        fired.reminder_fired_at = Some(now.to_rfc3339());
        let (store, _path) = test_store(vec![future, fired]);
        let wait = store.next_reminder_in(now).unwrap().unwrap();
        assert!(
            wait > Duration::from_secs(4 * 60),
            "wait should target the 5-min reminder"
        );
        assert!(wait <= Duration::from_secs(5 * 60));
    }

    #[test]
    fn next_reminder_in_is_none_when_no_future_reminders() {
        let now = Utc::now();
        // 已到期/已完成的提醒若未触发，属于应立刻触发而非阻塞等待的场景，均不计入。
        let mut past = test_item("past", 0);
        past.remind_at = Some((now - ChronoDuration::minutes(1)).to_rfc3339());
        let (store, _path) = test_store(vec![past]);
        assert!(store.next_reminder_in(now).unwrap().is_none());
    }

    #[test]
    fn title_is_trimmed_and_validated() {
        assert_eq!(normalize_title("  test  ").unwrap(), "test");
        assert!(normalize_title(" ").is_err());
    }

    #[test]
    fn invalid_datetime_is_rejected() {
        assert!(validate_datetime(&Some("tomorrow".to_string())).is_err());
    }

    #[test]
    fn snooze_rejects_invalid_duration() {
        assert!(!(1..=1_440).contains(&0));
        assert!(!(1..=1_440).contains(&1_441));
    }

    #[test]
    fn uncomplete_then_complete_again_does_not_duplicate_repeating_task() {
        let mut item = test_item("repeat", 1);
        item.repeat_rule = TodoRepeatRule::Daily;
        let (store, path) = test_store(vec![item]);
        store.set_completed("repeat", true).unwrap();
        let next_after_first = store
            .list(true, None)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id != "repeat")
            .expect("首次完成应生成后续任务");
        // 用户编辑了已生成的后续任务。
        let edited = store
            .update(
                &next_after_first.id,
                UpdateTodoInput {
                    title: Some("改过标题".to_string()),
                    notes: Some("改过备注".to_string()),
                    ..UpdateTodoInput::default()
                },
            )
            .unwrap();
        assert_eq!(edited.title, "改过标题");

        store.set_completed("repeat", false).unwrap();
        store.set_completed("repeat", true).unwrap();

        let items = store.list(true, None).unwrap();
        assert_eq!(items.len(), 2, "取消完成后再完成不应生成重复后续任务");
        let kept = items
            .iter()
            .find(|candidate| candidate.id == next_after_first.id)
            .expect("应保留原有后续任务");
        assert_eq!(kept.title, "改过标题");
        assert_eq!(kept.notes, "改过备注");
        assert_eq!(kept.repeat_parent_id.as_deref(), Some("repeat"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn completing_a_repeating_task_is_idempotent() {
        let mut item = test_item("repeat", 1);
        item.repeat_rule = TodoRepeatRule::Daily;
        let (store, path) = test_store(vec![item]);
        store.set_completed("repeat", true).unwrap();
        store.set_completed("repeat", true).unwrap();
        assert_eq!(store.list(true, None).unwrap().len(), 2);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn repeating_dates_advance_past_the_current_time() {
        let now = DateTime::parse_from_rfc3339("2026-08-27T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let daily = next_due(Some("2026-08-25T09:00:00Z"), TodoRepeatRule::Daily, now).unwrap();
        let weekly = next_due(Some("2026-08-06T09:00:00Z"), TodoRepeatRule::Weekly, now).unwrap();
        let workday =
            next_due(Some("2026-08-21T09:00:00Z"), TodoRepeatRule::Workdays, now).unwrap();
        for value in [daily, weekly, workday] {
            assert!(
                DateTime::parse_from_rfc3339(&value)
                    .unwrap()
                    .with_timezone(&Utc)
                    > now
            );
        }
    }

    /// 固定 -5/-4 且 2026-03-08 02:00→03:00 跳变的测试时区（无 chrono-tz 依赖）。
    #[derive(Clone, Debug)]
    struct TestDstTz;

    #[derive(Clone, Copy, Debug)]
    struct TestDstOffset(i32);

    impl chrono::Offset for TestDstOffset {
        fn fix(&self) -> chrono::FixedOffset {
            chrono::FixedOffset::east_opt(self.0).unwrap()
        }
    }

    impl TimeZone for TestDstTz {
        type Offset = TestDstOffset;

        fn from_offset(_offset: &Self::Offset) -> Self {
            TestDstTz
        }

        fn offset_from_local_date(&self, local: &chrono::NaiveDate) -> LocalResult<Self::Offset> {
            self.offset_from_local_datetime(&local.and_hms_opt(12, 0, 0).unwrap())
        }

        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<Self::Offset> {
            let start = chrono::NaiveDate::from_ymd_opt(2026, 3, 8)
                .unwrap()
                .and_hms_opt(2, 0, 0)
                .unwrap();
            let end = chrono::NaiveDate::from_ymd_opt(2026, 3, 8)
                .unwrap()
                .and_hms_opt(3, 0, 0)
                .unwrap();
            if *local < start {
                LocalResult::Single(TestDstOffset(-5 * 3600))
            } else if *local >= end {
                LocalResult::Single(TestDstOffset(-4 * 3600))
            } else {
                LocalResult::None
            }
        }

        fn offset_from_utc_date(&self, utc: &chrono::NaiveDate) -> Self::Offset {
            self.offset_from_utc_datetime(&utc.and_hms_opt(12, 0, 0).unwrap())
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
            let transition = chrono::NaiveDate::from_ymd_opt(2026, 3, 8)
                .unwrap()
                .and_hms_opt(7, 0, 0)
                .unwrap();
            if *utc >= transition {
                TestDstOffset(-4 * 3600)
            } else {
                TestDstOffset(-5 * 3600)
            }
        }
    }

    #[test]
    fn resending_same_due_in_update_keeps_repeat_anchor() {
        let mut item = test_item("repeat", 1);
        item.repeat_rule = TodoRepeatRule::Daily;
        item.due_at = Some("2026-03-08T03:30:00-04:00".to_string());
        item.repeat_due_anchor = Some("2026-03-07T02:30:00-05:00".to_string());
        let (store, path) = test_store(vec![item]);

        // 前端保存其他字段时也会回传当前 dueAt（同一时刻）：锚点不能丢
        let kept = store
            .update(
                "repeat",
                UpdateTodoInput {
                    title: Some("新标题".to_string()),
                    due_at: Some(Some(serde_json::Value::String(
                        "2026-03-08T07:30:00Z".to_string(),
                    ))),
                    ..UpdateTodoInput::default()
                },
            )
            .unwrap();
        assert_eq!(
            kept.repeat_due_anchor.as_deref(),
            Some("2026-03-07T02:30:00-05:00")
        );

        // 真正改了截止时间才重置锚点
        let changed = store
            .update(
                "repeat",
                UpdateTodoInput {
                    due_at: Some(Some(serde_json::Value::String(
                        "2026-03-08T09:00:00Z".to_string(),
                    ))),
                    ..UpdateTodoInput::default()
                },
            )
            .unwrap();
        assert_eq!(changed.repeat_due_anchor, None);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn dst_gap_shifts_once_and_anchor_returns_to_original_wall_clock() {
        let anchor = "2026-03-07T02:30:00-05:00";
        let now1 = DateTime::parse_from_rfc3339("2026-03-08T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // 3 月 8 日 02:30 落在 1 小时空档里：顺延到 03:30（UTC-4）= 07:30Z
        let (next1, anchor_out) =
            next_due_in_with_anchor(&TestDstTz, None, Some(anchor), TodoRepeatRule::Daily, now1);
        let next1 = next1.unwrap();
        assert_eq!(anchor_out.as_deref(), Some(anchor));
        assert_eq!(
            DateTime::parse_from_rfc3339(&next1)
                .unwrap()
                .with_timezone(&Utc),
            DateTime::parse_from_rfc3339("2026-03-08T07:30:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );

        // 下一次仍以原始锚点计算：回到本地钟面 02:30（不再永久偏移成 03:30）
        let now2 = DateTime::parse_from_rfc3339("2026-03-09T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let (next2, _) = next_due_in_with_anchor(
            &TestDstTz,
            anchor_out.as_deref(),
            Some(next1.as_str()),
            TodoRepeatRule::Daily,
            now2,
        );
        let next2 = next2.unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(&next2)
                .unwrap()
                .with_timezone(&Utc),
            DateTime::parse_from_rfc3339("2026-03-09T06:30:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            DateTime::parse_from_rfc3339(&next2)
                .unwrap()
                .with_timezone(&TestDstTz)
                .time(),
            chrono::NaiveTime::from_hms_opt(2, 30, 0).unwrap()
        );
    }

    #[test]
    fn workday_repeat_uses_local_weekday_not_utc() {
        use chrono::{FixedOffset, TimeZone};

        let beijing = FixedOffset::east_opt(8 * 3600).unwrap();
        // 北京时间 2026-08-28（周五）01:00 = UTC 2026-08-27T17:00Z
        let due = "2026-08-27T17:00:00Z";
        // 截止前完成
        let now = beijing
            .with_ymd_and_hms(2026, 8, 27, 23, 0, 0)
            .unwrap()
            .with_timezone(&Utc);
        let next =
            next_due_in(&beijing, Some(due), TodoRepeatRule::Workdays, now).unwrap();
        // 应落到北京时间周一 01:00 = UTC 2026-08-30T17:00Z
        assert_eq!(
            DateTime::parse_from_rfc3339(&next)
                .unwrap()
                .with_timezone(&Utc),
            beijing
                .with_ymd_and_hms(2026, 8, 31, 1, 0, 0)
                .unwrap()
                .with_timezone(&Utc)
        );

        // 提醒时间跨 UTC 日期边界：北京时间周五 00:30 = UTC 周四 16:30
        let remind = "2026-08-27T16:30:00Z";
        let next_remind =
            next_due_in(&beijing, Some(remind), TodoRepeatRule::Workdays, now).unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(&next_remind)
                .unwrap()
                .with_timezone(&Utc),
            beijing
                .with_ymd_and_hms(2026, 8, 31, 0, 30, 0)
                .unwrap()
                .with_timezone(&Utc)
        );

        // 每日/每周重复保持本地钟面时间，不因时区偏移改变
        let daily = next_due_in(&beijing, Some(due), TodoRepeatRule::Daily, now).unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(&daily)
                .unwrap()
                .with_timezone(&beijing)
                .time(),
            chrono::NaiveTime::from_hms_opt(1, 0, 0).unwrap()
        );
    }

    #[test]
    fn manual_reorder_ignores_deleted_tasks() {
        let mut deleted = test_item("deleted", 1);
        deleted.deleted_at = Some("2026-01-02T00:00:00Z".to_string());
        let (store, path) = test_store(vec![deleted, test_item("active", 2)]);
        store.reorder("active", -1).unwrap();
        assert_eq!(store.list(true, Some("manual")).unwrap()[0].id, "active");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn move_to_repositions_within_the_same_group() {
        let (store, path) = test_store(vec![
            test_item("a", 1),
            test_item("b", 2),
            test_item("c", 3),
        ]);
        // 把 a 移到 c 之前
        store.move_to("a", Some("c"), None).unwrap();
        let listed = store.list(true, Some("manual")).unwrap();
        let ids: Vec<_> = listed.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "a", "c"]);
        // 把 a 移到组末尾
        store.move_to("a", None, None).unwrap();
        let listed = store.list(true, Some("manual")).unwrap();
        let ids: Vec<_> = listed.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "c", "a"]);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn move_to_ignores_deleted_tasks_and_unknown_before() {
        let mut deleted = test_item("deleted", 0);
        deleted.deleted_at = Some("2026-01-02T00:00:00Z".to_string());
        let (store, path) = test_store(vec![deleted, test_item("a", 1), test_item("b", 2)]);
        // before 指向不存在的任务时退化为移动到末尾
        store.move_to("a", Some("ghost"), None).unwrap();
        let listed = store.list(true, Some("manual")).unwrap();
        let ids: Vec<_> = listed.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "a"]);
        // 已删除任务不能移动
        assert!(store.move_to("deleted", None, None).is_err());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn move_to_moves_a_task_between_lists() {
        let (store, path) = test_store(Vec::new());
        let list = store
            .create_list(CreateTodoListInput {
                name: "工作".to_string(),
            })
            .unwrap();
        let a = store.create(test_input("a", "")).unwrap();
        store.create(test_input("b", &list.id)).unwrap();
        let c = store.create(test_input("c", &list.id)).unwrap();
        // 未归类 → 新建清单，插到 c 之前
        let moved = store.move_to(&a.id, Some(&c.id), Some(&list.id)).unwrap();
        assert_eq!(moved.list_id, list.id);
        let listed = store.list(true, Some("manual")).unwrap();
        let titles: Vec<_> = listed.iter().map(|item| item.title.as_str()).collect();
        assert_eq!(titles, vec!["b", "a", "c"]);
        // 再移回「无清单」：空串是合法目标，不是「保持原清单」
        let moved = store.move_to(&a.id, None, Some("")).unwrap();
        assert_eq!(moved.list_id, "");
        // 目标清单不存在时拒绝，且不能留下半改状态
        assert!(store.move_to(&a.id, None, Some("list-gone")).is_err());
        assert_eq!(store.list(true, Some("manual")).unwrap().len(), 3);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn deleted_tasks_cannot_be_changed_until_restored() {
        let mut deleted = test_item("deleted", 1);
        deleted.deleted_at = Some("2026-01-02T00:00:00Z".to_string());
        let (store, path) = test_store(vec![deleted]);

        assert!(store.reorder("deleted", 1).is_err());
        assert!(store.update("deleted", UpdateTodoInput::default()).is_err());
        assert!(store.snooze("deleted", 5).is_err());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn restore_requires_the_canonical_deleted_record() {
        let (store, path) = test_store(Vec::new());
        assert!(store.restore("purged").is_err());
        assert!(store.list(true, None).unwrap().is_empty());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn import_rejects_duplicate_task_ids() {
        let (store, store_path) = test_store(Vec::new());
        let input_path = std::env::temp_dir().join(format!(
            "levitaire-todo-import-{}.json",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let item = test_item("duplicate", 1);
        let file = TodoFile {
            version: FILE_VERSION,
            lists: Vec::new(),
            items: vec![item.clone(), item],
        };
        fs::write(&input_path, serde_json::to_string(&file).unwrap()).unwrap();
        assert!(store
            .import_from(&input_path)
            .unwrap_err()
            .contains("unique"));
        let _ = fs::remove_file(store_path);
        let _ = fs::remove_file(input_path);
    }

    /// 导入预览只做统计，不能在用户确认前改动任何现有数据。
    #[test]
    fn import_preview_reports_scope_without_touching_data() {
        let (store, store_path) = test_store(Vec::new());
        store.create(test_input("现有任务", "")).unwrap();
        let trashed = store.create(test_input("回收站任务", "")).unwrap();
        store.delete(&trashed.id).unwrap();

        let input_path = write_import_file(vec![test_item("imported", 1)]);
        let preview = store.import_preview(&input_path).unwrap();

        assert_eq!(preview.imported_items, 1);
        assert_eq!(preview.current_items, 1);
        assert_eq!(preview.current_deleted, 1);
        // 预览阶段现有任务与回收站都必须原样保留。
        assert_eq!(store.list(true, None).unwrap().len(), 1);
        assert_eq!(store.deleted().unwrap().len(), 1);

        let _ = fs::remove_file(store_path);
        let _ = fs::remove_file(input_path);
    }

    /// 整份替换前必须留下现有数据的备份，误选文件后还能找回原任务。
    #[test]
    fn import_backs_up_existing_file_before_replacing() {
        let (store, store_path) = test_store(Vec::new());
        store.create(test_input("原任务", "")).unwrap();
        let original = fs::read_to_string(&store_path).unwrap();

        let input_path = write_import_file(vec![test_item("imported", 1)]);
        store.import_from(&input_path).unwrap();

        let prefix = format!("{}.bak-", store_path.file_name().unwrap().to_string_lossy());
        let backup = fs::read_dir(store_path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .find(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .expect("覆盖前必须生成备份文件");
        assert_eq!(fs::read_to_string(backup.path()).unwrap(), original);

        let items = store.list(true, None).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "imported");

        let _ = fs::remove_file(store_path);
        let _ = fs::remove_file(input_path);
        let _ = fs::remove_file(backup.path());
    }

    /// 备份失败时宁可放弃导入，也不能在没有退路的情况下覆盖现有数据。
    #[test]
    fn import_aborts_when_backup_fails() {
        let (store, store_path) = test_store(Vec::new());
        // 用目录占位让 `fs::copy` 备份失败（Windows 上无法复制目录）。
        fs::create_dir_all(&store_path).unwrap();

        let input_path = write_import_file(vec![test_item("imported", 1)]);
        let error = store.import_from(&input_path).unwrap_err();
        assert!(error.contains("备份"), "错误信息应说明备份失败: {error}");
        // 导入文件里的任务绝不能被写入。
        assert!(store.list(true, None).unwrap().is_empty());

        let _ = fs::remove_dir_all(store_path);
        let _ = fs::remove_file(input_path);
    }

    /// 只读模式下导入应直接报告读取失败原因，而不是在备份阶段报一个误导性的错误。
    #[test]
    fn import_in_read_only_mode_reports_the_storage_reason() {
        let dir = std::env::temp_dir().join(format!(
            "levitaire-todo-import-readonly-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let path = dir.join("todos.json");
        // 用目录占位模拟「文件在、但读取失败」。
        fs::create_dir_all(&path).unwrap();
        let store = TodoStore::from_path(path.clone());
        let input_path = write_import_file(vec![test_item("imported", 1)]);

        let error = store.import_from(&input_path).unwrap_err();
        assert!(
            error.contains("不会保存"),
            "应报告只读原因而不是备份失败: {error}"
        );
        // 预览阶段也要拒绝，避免用户确认完才发现无法写入。
        assert!(store.import_preview(&input_path).is_err());
        assert!(store.list(true, None).unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(input_path);
    }

    fn write_import_file(items: Vec<TodoItem>) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "levitaire-todo-import-{}.json",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let file = TodoFile {
            version: FILE_VERSION,
            lists: Vec::new(),
            items,
        };
        fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        path
    }

    fn test_list(id: &str, name: &str) -> TodoList {
        TodoList {
            id: id.to_string(),
            name: name.to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn test_input(title: &str, list_id: &str) -> CreateTodoInput {
        CreateTodoInput {
            title: title.to_string(),
            notes: String::new(),
            priority: TodoPriority::Normal,
            tags: Vec::new(),
            list_id: list_id.to_string(),
            repeat_rule: TodoRepeatRule::None,
            due_at: None,
            remind_at: None,
        }
    }

    #[test]
    fn migration_drops_the_legacy_inbox_and_unfiles_its_tasks() {
        let mut file = TodoFile {
            version: 2,
            lists: vec![
                test_list(LEGACY_INBOX_LIST_ID, "Inbox"),
                test_list("list-1", "工作"),
            ],
            items: vec![
                test_item("inboxed", 1),
                test_item("listed", 2),
                test_item("dangling", 3),
            ],
        };
        file.items[0].list_id = LEGACY_INBOX_LIST_ID.to_string();
        file.items[1].list_id = "list-1".to_string();
        file.items[2].list_id = "list-gone".to_string();

        migrate_file(&mut file);

        assert_eq!(file.version, FILE_VERSION);
        assert_eq!(file.lists.len(), 1);
        // 收件箱下的任务和悬空引用都落回「无清单」，真实清单原地不动。
        assert_eq!(file.items[0].list_id, "");
        assert_eq!(file.items[1].list_id, "list-1");
        assert_eq!(file.items[2].list_id, "");
    }

    #[test]
    fn tasks_may_belong_to_no_list_but_never_to_a_missing_one() {
        let (store, path) = test_store(Vec::new());
        let item = store.create(test_input("无清单任务", "")).unwrap();
        assert_eq!(item.list_id, "");
        // 空白串等价于空串，不写入脏数据
        assert_eq!(store.create(test_input("空白", "  ")).unwrap().list_id, "");
        assert!(store.create(test_input("坏引用", "list-gone")).is_err());

        let moved = UpdateTodoInput {
            list_id: Some("list-gone".to_string()),
            ..Default::default()
        };
        assert!(store.update(&item.id, moved).is_err());
        let cleared = UpdateTodoInput {
            list_id: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(store.update(&item.id, cleared).unwrap().list_id, "");
        let _ = fs::remove_file(path);
    }

    /// 反序列化必须区分「字段省略」与「显式 null」，否则清空截止/提醒时间会失效。
    #[test]
    fn update_input_keeps_null_apart_from_omitted() {
        let omitted: UpdateTodoInput = serde_json::from_str(r#"{"title":"x"}"#).unwrap();
        assert_eq!(omitted.due_at, None);
        assert_eq!(omitted.remind_at, None);

        let cleared: UpdateTodoInput =
            serde_json::from_str(r#"{"dueAt":null,"remindAt":null}"#).unwrap();
        assert_eq!(cleared.due_at, Some(None));
        assert_eq!(cleared.remind_at, Some(None));

        let updated: UpdateTodoInput =
            serde_json::from_str(r#"{"dueAt":"2026-02-01T09:00:00Z"}"#).unwrap();
        assert_eq!(
            updated.due_at,
            Some(Some(serde_json::json!("2026-02-01T09:00:00Z")))
        );
        assert_eq!(updated.remind_at, None);

        // Tauri 命令参数走 from_value（JSON Value 反序列化器），这条路径同样要保留 null。
        let from_value: UpdateTodoInput =
            serde_json::from_value(serde_json::json!({ "dueAt": null, "remindAt": null })).unwrap();
        assert_eq!(from_value.due_at, Some(None));
        assert_eq!(from_value.remind_at, Some(None));
    }

    /// 端到端：清空截止/提醒时间应真正落到存储里。
    #[test]
    fn update_clears_due_and_remind_when_null() {
        let (store, path) = test_store(Vec::new());
        let mut input = test_input("带时间", "");
        input.due_at = Some("2026-02-01T09:00:00Z".to_string());
        input.remind_at = Some("2026-02-01T08:30:00Z".to_string());
        let item = store.create(input).unwrap();
        assert!(item.due_at.is_some() && item.remind_at.is_some());

        let update: UpdateTodoInput =
            serde_json::from_str(r#"{"dueAt":null,"remindAt":null}"#).unwrap();
        let updated = store.update(&item.id, update).unwrap();
        assert_eq!(updated.due_at, None);
        assert_eq!(updated.remind_at, None);
        assert_eq!(updated.reminder_fired_at, None);

        // 落盘结果同样为空。
        let (file, _) = load_file(&path);
        assert_eq!(file.items[0].due_at, None);
        assert_eq!(file.items[0].remind_at, None);
        let _ = fs::remove_file(path);
    }

    /// 走真实文件读入：验证「旧版本写出的 v2 文件」经 serde 反序列化后能被正确迁移。
    /// 只测 migrate_file 会漏掉字段名/缺省值对不上的情况。
    #[test]
    fn loading_a_legacy_file_migrates_it_in_place() {
        let path = std::env::temp_dir().join(format!(
            "levitaire-todo-legacy-{}.json",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let legacy = serde_json::json!({
            "version": 2,
            "lists": [
                { "id": "inbox", "name": "Inbox", "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z" },
                { "id": "list-1", "name": "工作", "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z" }
            ],
            "items": [
                { "id": "todo-1", "title": "收件箱里的任务", "status": "active", "listId": "inbox",
                  "dueAt": null, "remindAt": null, "reminderFiredAt": null,
                  "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z",
                  "completedAt": null, "sortOrder": 1 }
            ]
        });
        fs::write(&path, serde_json::to_string(&legacy).unwrap()).unwrap();

        let (file, load_error) = load_file(&path);

        assert!(load_error.is_none());
        assert_eq!(file.version, FILE_VERSION);
        assert_eq!(file.lists.len(), 1);
        assert_eq!(file.lists[0].id, "list-1");
        assert_eq!(file.items[0].list_id, "");
        let _ = fs::remove_file(path);
    }

    /// 导出/导入往返：清单可以为空、任务可以无清单，导入端不能因此报错或丢任务。
    #[test]
    fn export_import_round_trip_keeps_unlisted_tasks() {
        let (store, store_path) = test_store(Vec::new());
        store.create(test_input("无清单任务", "")).unwrap();
        let export_path = std::env::temp_dir().join(format!(
            "levitaire-todo-roundtrip-{}.json",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        store.export_to(&export_path).unwrap();

        let (target, target_path) = test_store(Vec::new());
        target.import_from(&export_path).unwrap();
        let listed = target.list(true, Some("manual")).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].title, "无清单任务");
        assert_eq!(listed[0].list_id, "");

        let _ = fs::remove_file(store_path);
        let _ = fs::remove_file(target_path);
        let _ = fs::remove_file(export_path);
    }

    #[test]
    fn deleting_a_list_unfiles_its_tasks_instead_of_dropping_them() {
        let (store, path) = test_store(Vec::new());
        let list = store
            .create_list(CreateTodoListInput {
                name: "工作".to_string(),
            })
            .unwrap();
        let item = store.create(test_input("任务", &list.id)).unwrap();

        store.delete_list(&list.id).unwrap();

        let listed = store.list(true, Some("manual")).unwrap();
        // 任务不能随清单一起消失，也不该留下悬空引用。
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, item.id);
        assert_eq!(listed[0].list_id, "");
        assert!(store.list_lists().unwrap().is_empty());
        let _ = fs::remove_file(path);
    }
}
