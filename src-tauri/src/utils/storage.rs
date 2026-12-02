//! 用户数据文件的读取保护。
//!
//! 「文件不存在」和「文件读不出来」必须区别对待：前者是首次使用，可以按空数据
//! 开始并正常写回；后者（杀毒软件占用、权限、IO 错误）下原文件通常仍然完好，
//! 若把它当成空数据继续保存，下一次写入就会把整份用户数据覆盖掉。
//!
//! 读取失败时这里尽力复制一份备份，并把可直接展示给用户的说明交给调用方；
//! 调用方必须进入只读状态，拒绝任何写回。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::Utc;

/// 数据文件加载时发现的问题：需要告知用户，并可能要求拒绝写回。
///
/// 「内容损坏、已备份」这类情况只是提示，原文件已挪走，可以继续写入；
/// 「读取失败」才必须只读。两者不能共用同一个 `Option<String>` —— 否则
/// 前端提示与写回闸门会互相牵制（要么提示被吞掉，要么备份后仍拒绝写入）。
#[derive(Clone)]
pub(crate) struct LoadIssue {
    /// 直接展示给用户的说明。
    pub message: String,
    /// 是否必须拒绝写回。
    pub readonly: bool,
}

impl LoadIssue {
    pub fn readonly(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            readonly: true,
        }
    }

    pub fn info(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            readonly: false,
        }
    }

    pub fn is_readonly(&self) -> bool {
        self.readonly
    }
}

/// Windows 在网络共享 / 可移动盘未就绪时返回的错误码：路径本身不可达，
/// 连「文件是否存在」都无法判断，不能当成首次使用。
pub(crate) fn unreachable_path_error(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        const ERROR_INVALID_DRIVE: i32 = 15;
        const ERROR_NOT_READY: i32 = 21;
        const ERROR_BAD_NETPATH: i32 = 53;
        const ERROR_DEV_NOT_EXIST: i32 = 55;
        const ERROR_BAD_NET_NAME: i32 = 67;
        const ERROR_NETWORK_UNREACHABLE: i32 = 1231;
        const ERROR_HOST_UNREACHABLE: i32 = 1232;
        matches!(
            error.raw_os_error(),
            Some(
                ERROR_INVALID_DRIVE
                    | ERROR_NOT_READY
                    | ERROR_BAD_NETPATH
                    | ERROR_DEV_NOT_EXIST
                    | ERROR_BAD_NET_NAME
                    | ERROR_NETWORK_UNREACHABLE
                    | ERROR_HOST_UNREACHABLE
            )
        )
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

/// 数据文件的读取结果。
pub(crate) enum ReadFile {
    /// 文件不存在：首次使用，按空数据开始且可以正常写回。
    Missing,
    /// 读取成功。
    Read(String),
    /// 文件能读出来，但不是合法 UTF-8（内容损坏）：调用方应调用
    /// [`backup_corrupt_file`] 旁置原文件；备份失败时必须进入只读。
    Corrupt,
    /// 读取失败：原文件可能仍然完好。调用方必须拒绝写回。
    Failed { message: String },
}

/// 读取文本文件，并把「读取失败」与「文件不存在」区分开。
///
/// `label` 用于给用户看的错误信息（如「待办文件」）。
pub(crate) fn read_file(path: &Path, label: &str) -> ReadFile {
    match fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => ReadFile::Read(text),
            // 能读出来但解码失败属于内容损坏，与「读不出来」不同：
            // 原文件可以旁置备份后重新开始。
            Err(_) => ReadFile::Corrupt,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Windows 在网络共享 / 可移动盘未就绪时也会把 BAD_NETPATH、
            // INVALID_DRIVE 之类映射成 NotFound。这类错误说明路径本身不可达，
            // 再探测父目录只会重复吃一次同样的超时，直接按读取失败处理
            // （必须先判 unreachable：`&&` 的短路保证不会多探一次）。
            let parent_accessible = !unreachable_path_error(&error)
                && path
                    .parent()
                    .map(|parent| parent.as_os_str().is_empty() || parent.is_dir())
                    .unwrap_or(true);
            if parent_accessible {
                ReadFile::Missing
            } else {
                crate::utils::logger::log(
                    "storage",
                    &format!("{label}所在目录不可访问 ({path:?}): {error}"),
                );
                ReadFile::Failed {
                    message: format!(
                        "{label}所在目录当前不可访问（{error}），无法确认原文件是否存在。为避免覆盖原数据，本次运行不会保存任何修改，请检查磁盘或网络位置后重启应用"
                    ),
                }
            }
        }
        Err(error) => {
            crate::utils::logger::log("storage", &format!("{label}读取失败 ({path:?}): {error}"));
            let message = match backup_copy(path) {
                Some(backup) => format!(
                    "{label}读取失败（{error}），已尽力备份为 {}。为避免覆盖原数据，本次运行不会保存任何修改，请关闭占用该文件的程序后重启应用",
                    backup
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| backup.display().to_string())
                ),
                None => format!(
                    "{label}读取失败（{error}），且无法备份。为避免覆盖原数据，本次运行不会保存任何修改，请关闭占用该文件的程序后重启应用"
                ),
            };
            ReadFile::Failed { message }
        }
    }
}

/// 内容损坏时把原文件改名旁置，返回备份路径。
///
/// 备份失败时返回可直接展示给用户的原因 —— 此时原文件仍占着原路径，
/// 调用方必须进入只读，否则下一次保存会把它覆盖掉。
pub(crate) fn backup_corrupt_file(path: &Path, label: &str) -> Result<PathBuf, String> {
    let backup = backup_path(path);
    match fs::rename(path, &backup) {
        Ok(()) => Ok(backup),
        Err(error) => {
            crate::utils::logger::log(
                "storage",
                &format!("{label}损坏后备份失败 ({path:?}): {error}"),
            );
            Err(format!(
                "{label}内容损坏（{error}），且无法备份。为避免覆盖原数据，本次运行不会保存任何修改，请关闭占用该文件的程序后重启应用"
            ))
        }
    }
}

/// 覆盖已有数据文件前复制一份备份（原文件保持不动）。
///
/// 文件不存在（首次使用）时返回 `Ok(None)`。复制失败时必须返回错误让调用方
/// 放弃覆盖 —— 不允许在没有退路的情况下整份替换用户数据。
///
/// 直接尝试复制、用 `NotFound` 判断「首次使用」，而不是先 `exists()`：
/// 权限异常时 `exists()` 只会返回 false，会静默跳过备份。
pub(crate) fn backup_before_overwrite(path: &Path, label: &str) -> Result<Option<PathBuf>, String> {
    let backup = backup_path(path);
    match fs::copy(path, &backup) {
        Ok(_) => Ok(Some(backup)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            // 复制可能已留下半截文件，不能把它当成可用备份。
            let _ = fs::remove_file(&backup);
            crate::utils::logger::log(
                "storage",
                &format!("{label}覆盖前备份失败 ({path:?}): {error}"),
            );
            Err(format!(
                "{label}备份失败（{error}），为避免覆盖原数据，本次操作已取消"
            ))
        }
    }
}

/// 读取失败时尽力复制一份备份（不移动原文件）。
fn backup_copy(path: &Path) -> Option<PathBuf> {
    let backup = backup_path(path);
    match fs::copy(path, &backup) {
        Ok(_) => Some(backup),
        Err(error) => {
            // 复制可能已留下半截文件：不能让它留在同目录里冒充可用备份。
            let _ = fs::remove_file(&backup);
            crate::utils::logger::log("storage", &format!("数据文件备份失败 ({path:?}): {error}"));
            None
        }
    }
}

/// 生成 `<文件名>.bak-<毫秒时间戳>` 形式的备份路径。
///
/// 目标已存在时追加序号，避免时钟回拨或同毫秒内的第二次备份静默覆盖旧备份。
fn backup_path(path: &Path) -> PathBuf {
    let stamp = Utc::now().timestamp_millis();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "data".to_string());
    let mut seq = 0u32;
    loop {
        let suffix = if seq == 0 {
            stamp.to_string()
        } else {
            format!("{stamp}-{seq}")
        };
        let candidate = path.with_file_name(format!("{name}.bak-{suffix}"));
        if !candidate.exists() || seq == u32::MAX {
            return candidate;
        }
        seq += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!("levitaire-storage-{name}-{stamp}"))
    }

    #[test]
    fn missing_valid_corrupt_and_unreadable_are_distinguished() {
        let missing = temp_path("missing");
        assert!(matches!(read_file(&missing, "测试文件"), ReadFile::Missing));

        let valid = temp_path("valid.json");
        fs::write(&valid, "{\"ok\":true}").unwrap();
        assert!(matches!(
            read_file(&valid, "测试文件"),
            ReadFile::Read(text) if text == "{\"ok\":true}"
        ));

        // 能读出来但不是合法 UTF-8：属于内容损坏，可旁置备份后继续。
        let corrupt = temp_path("corrupt.json");
        fs::write(&corrupt, [0xFF, 0xFE, 0x00]).unwrap();
        assert!(matches!(read_file(&corrupt, "测试文件"), ReadFile::Corrupt));
        let backup = backup_corrupt_file(&corrupt, "测试文件").expect("损坏文件应能旁置备份");
        assert!(backup.exists(), "备份必须存在");
        assert!(!corrupt.exists(), "原文件应已移走");

        // 用目录占位模拟「文件在、但读取失败」。
        let unreadable = temp_path("unreadable.json");
        fs::create_dir_all(&unreadable).unwrap();
        assert!(matches!(
            read_file(&unreadable, "测试文件"),
            ReadFile::Failed { .. }
        ));
        assert!(unreadable.is_dir(), "读取失败时不能动原文件");

        let _ = fs::remove_file(&valid);
        let _ = fs::remove_file(&backup);
        let _ = fs::remove_dir_all(&unreadable);
    }

    /// 父目录不可访问时，NotFound 不能当成「首次使用」：网络盘/可移动盘
    /// 未就绪时 Windows 也会返回 NotFound，若按空数据启动，恢复后会覆盖真实文件。
    #[test]
    fn missing_file_with_unreachable_parent_is_not_treated_as_first_use() {
        let orphan = temp_path("no-such-parent").join("data.json");
        assert!(matches!(
            read_file(&orphan, "测试文件"),
            ReadFile::Failed { .. }
        ));
    }

    /// 内容损坏但原文件不允许改名（例如被只允许共享读的进程占用）时，
    /// 备份会失败，调用方必须进入只读，原文件原地保留。
    #[cfg(windows)]
    #[test]
    fn corrupt_file_that_cannot_be_renamed_stays_protected() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x0000_0001;

        let path = temp_path("corrupt-locked.json");
        fs::write(&path, "not json").unwrap();
        let holder = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();

        assert!(matches!(read_file(&path, "测试文件"), ReadFile::Read(_)));
        assert!(
            backup_corrupt_file(&path, "测试文件").is_err(),
            "不允许删除共享时 rename 必须失败"
        );
        assert!(path.exists(), "rename 失败时原文件必须原地保留");

        drop(holder);
        let _ = fs::remove_file(&path);
    }

    /// 复现验收场景：文件被独占锁住时读取失败，必须报告且不能改动原文件。
    #[cfg(windows)]
    #[test]
    fn exclusively_locked_file_is_reported_and_left_untouched() {
        use std::os::windows::fs::OpenOptionsExt;

        let path = temp_path("locked.json");
        fs::write(&path, "{\"keep\":true}").unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();

        assert!(matches!(
            read_file(&path, "测试文件"),
            ReadFile::Failed { .. }
        ));

        // 解锁后原文件内容保持不变。
        drop(lock);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"keep\":true}");
        let _ = fs::remove_file(&path);
    }
}
