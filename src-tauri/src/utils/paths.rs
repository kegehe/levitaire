//! 用户数据目录的分层。
//!
//! - **Roaming**（`%APPDATA%\levitaire`）：只放小体积、值得跟着用户走的文本配置
//!   （`config.json`、`todo.json`、`timer.json`、`notes.json`、`shelf.json`、审计日志）。
//! - **Local**（`%LOCALAPPDATA%\levitaire`）：放副本、隔离区、安装包、便签图片这类
//!   大体积数据。它们不是「配置」，跟着漫游配置文件同步到服务器只会拖慢登录，
//!   在 FSLogix / 域漫游环境里还可能撑爆配置文件配额。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// 复制时的最大目录深度，防止异常目录树把递归栈打爆。
const MAX_COPY_DEPTH: usize = 128;

/// 小体积文本配置的根：`%APPDATA%\levitaire`。
pub(crate) fn roaming_root() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("levitaire")
}

/// 大体积数据的根：`%LOCALAPPDATA%\levitaire`。
pub(crate) fn local_root() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("levitaire")
}

/// 一次 Roaming → Local 迁移的结果。
pub(crate) struct Migration {
    /// 旧版本使用的位置（Roaming）。
    pub legacy: PathBuf,
    /// 新位置（Local）。
    pub target: PathBuf,
    /// 本次实际应使用的位置：迁移失败且新位置还没有任何数据时退回 `legacy`；
    /// 旧位置是否可达都无法确认时也优先保留 `legacy`（等共享恢复后数据仍在原处），
    /// 避免已有数据在界面上“消失”。
    pub active: PathBuf,
}

/// 把旧版本放在 Roaming 的大体积目录搬到 Local。
///
/// 只做一次搬运；失败不会阻止应用启动，也不会在目标留下半成品。
pub(crate) fn migrate_to_local(rel: impl AsRef<Path>) -> Migration {
    let legacy = roaming_root().join(rel.as_ref());
    let target = local_root().join(rel.as_ref());
    // 某些平台上 data_dir 与 data_local_dir 是同一个目录（如 Linux 的 XDG
    // 默认值）：没有可迁移的目标，直接使用。
    if legacy == target {
        return Migration {
            legacy,
            target: target.clone(),
            active: target,
        };
    }

    let state = legacy_state(&legacy);
    let attempted = matches!(state, LegacyState::Present);
    let result = if attempted {
        migrate_dir(&legacy, &target)
    } else {
        Ok(true)
    };
    // 本次使用哪个目录：
    // - 旧位置确实存在：成功（含部分成功 Ok(false)）就用新位置；失败时若目标里
    //   已有上次迁移的完整文件也继续用，否则退回旧位置。部分成功的剩余内容
    //   仍留在 Roaming（同名冲突按设计保留双方、不覆盖，删不掉的项下次再试）。
    // - 旧位置确实不存在：直接用新位置。
    // - 无法确认（共享/漫游盘暂不可达）：上次已迁移过才用新位置，否则保留旧路径 ——
    //   等共享恢复后数据仍在原处，不会被一次网络超时误判成「没有旧数据」。
    let active = match state {
        LegacyState::Present => match &result {
            Ok(_) => target.clone(),
            Err(_) if has_entries(&target) => target.clone(),
            Err(_) => legacy.clone(),
        },
        LegacyState::Absent => target.clone(),
        LegacyState::Unknown if has_entries(&target) => target.clone(),
        LegacyState::Unknown => legacy.clone(),
    };
    // 只在真的发现旧目录时才写日志：否则每次启动都会误报「已迁移」。
    if attempted {
        match &result {
            Ok(true) => crate::utils::logger::log(
                "paths",
                &format!("已把 {} 迁移到 {}", legacy.display(), target.display()),
            ),
            Ok(false) => crate::utils::logger::log(
                "paths",
                &format!(
                    "{} 只迁移了一部分（目标已有同名项或有个别文件删不掉），剩余内容仍留在 Roaming，本次使用 {}",
                    legacy.display(),
                    active.display()
                ),
            ),
            Err(error) => crate::utils::logger::log(
                "paths",
                &format!(
                    "迁移 {} 到 {} 失败：{error}，本次使用 {}（目标里已改名的完整文件继续可用，下次启动会再试）",
                    legacy.display(),
                    target.display(),
                    active.display()
                ),
            ),
        }
    } else if matches!(state, LegacyState::Unknown) {
        crate::utils::logger::log(
            "paths",
            &format!(
                "无法确认 {} 是否存在（所在位置暂不可达），本次使用 {}",
                legacy.display(),
                active.display()
            ),
        );
    }
    Migration {
        legacy,
        target,
        active,
    }
}

/// 旧位置的真实状态。`Path::exists()` 在共享盘不可达时也返回 false，
/// 会把「暂时读不到」误判成「没有旧数据」。
#[derive(Clone, Copy)]
enum LegacyState {
    Present,
    Absent,
    Unknown,
}

fn legacy_state(path: &Path) -> LegacyState {
    match fs::metadata(path) {
        Ok(_) => LegacyState::Present,
        Err(error) if crate::utils::storage::unreachable_path_error(&error) => LegacyState::Unknown,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Windows 在网络共享 / 可移动盘未就绪时也会把 BAD_NETPATH 之类
            // 映射成 NotFound：只有父目录可访问，才能确认旧数据确实不存在。
            let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            else {
                return LegacyState::Absent;
            };
            match fs::metadata(parent) {
                Ok(meta) if meta.is_dir() => LegacyState::Absent,
                Ok(_) => LegacyState::Unknown,
                Err(parent_error)
                    if crate::utils::storage::unreachable_path_error(&parent_error)
                        || (parent_error.kind() == io::ErrorKind::NotFound && is_unc(parent)) =>
                {
                    LegacyState::Unknown
                }
                // 父目录在本地也不存在：确实没有旧数据。
                Err(_) => LegacyState::Absent,
            }
        }
        Err(_) => LegacyState::Unknown,
    }
}

/// UNC 路径（`\\server\share\...`，不含 `\\?\` 长路径前缀）。
fn is_unc(path: &Path) -> bool {
    let text = path.as_os_str().to_string_lossy();
    text.starts_with(r"\\") && !text.starts_with(r"\\?\")
}

/// 搬运目录。返回 `true` 表示旧目录已清空（全部搬完），`false` 表示还有内容
/// 留在原处（目标已有同名项，或个别源文件删不掉）。
///
/// **目标里只会出现完整文件**：所有内容先复制到目标旁边的 staging 目录，
/// 全部成功后才逐个 rename 到最终位置（同为元数据操作，不会写出截断文件）。
/// 任何失败都不会让目标目录出现半成品；下次启动删掉残留 staging 重新来。
pub(crate) fn migrate_dir(from: &Path, to: &Path) -> io::Result<bool> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    // 同卷且目标不存在：整目录 rename 是最快（瞬时、原子）、也是唯一能原样带走
    // junction/符号链接而不复制内容的方式。失败（跨卷、有文件被独占）再走 staging。
    if !to.exists() && fs::rename(from, to).is_ok() {
        return Ok(true);
    }
    if to.exists() {
        merge_dir(from, to)
    } else {
        move_dir(from, to)
    }
}

/// 首次迁移（目标不存在）：整棵复制到 staging → 原子改名为目标 → 删源。
fn move_dir(from: &Path, to: &Path) -> io::Result<bool> {
    let staging = staging_path(to);
    // 上次崩溃留下的 staging 是半成品（源一定还完整），先丢掉；即使下面的
    // 预扫描失败也不会把垃圾留在 Local。
    if !remove_path(&staging) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "无法清理上次迁移的临时目录",
        ));
    }
    // 跨卷复制前先做一次只读元数据预扫描：含链接或层级过深时立刻失败，
    // 不产生任何数据复制 —— 否则每次启动都会白复制一遍再失败。
    verify_tree(from)?;
    if let Err(error) = copy_tree(from, &staging) {
        remove_path(&staging);
        return Err(error);
    }
    if let Err(error) = fs::rename(&staging, to) {
        remove_path(&staging);
        return Err(error);
    }
    Ok(remove_children(from))
}

/// 目标已存在（上次迁移中断）：把缺失项先全部复制到 staging，再逐个改名到目标，
/// 全部就位后才删源。目标里已有同名项时先确认是否同一份完整数据 ——
/// 是（上次在「已改名、未删源」之间中断）就补删源，不是则保留双方、绝不覆盖。
fn merge_dir(from: &Path, to: &Path) -> io::Result<bool> {
    let staging = staging_path(to);
    if !remove_path(&staging) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "无法清理上次迁移的临时目录",
        ));
    }
    fs::create_dir_all(&staging)?;

    let mut pending: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
    let mut conflict = false;
    let mut leftover = false;
    let copied = (|| -> io::Result<()> {
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let source = entry.path();
            let final_path = to.join(entry.file_name());
            if final_path.exists() {
                // 目标里已有同名项。只有确认两棵树内容完全一致（= 上次迁移
                // 已经完整复制过去，只是没来得及删源）才补删源，让旧数据离开
                // Roaming；对不上就是真正的冲突，保留双方、绝不覆盖。
                //
                // 比较失败（文件被占用/权限）按「不同」处理并继续处理其余条目：
                // 不能因为一个文件读不了就让整次迁移中止，否则本次会话里还没搬
                // 的条目会从界面上消失。
                match same_tree(&source, &final_path) {
                    Ok(true) => {
                        if !remove_path(&source) {
                            leftover = true;
                        }
                    }
                    Ok(false) => conflict = true,
                    Err(error) => {
                        crate::utils::logger::log(
                            "paths",
                            &format!(
                                "比较 {} 与 {} 失败：{error}，保留双方",
                                source.display(),
                                final_path.display()
                            ),
                        );
                        conflict = true;
                    }
                }
                continue;
            }
            let staged = staging.join(entry.file_name());
            copy_tree(&source, &staged)?;
            pending.push((source, staged, final_path));
        }
        Ok(())
    })();
    if let Err(error) = copied {
        remove_path(&staging);
        return Err(error);
    }
    for (index, (_, staged, final_path)) in pending.iter().enumerate() {
        if let Err(error) = fs::rename(staged, final_path) {
            // 已经改名成功的项：目标上是完整副本，源可以删了。
            for (source, _, _) in &pending[..index] {
                remove_path(source);
            }
            remove_path(&staging);
            return Err(error);
        }
    }
    let _ = fs::remove_dir(&staging);

    for (source, _, _) in &pending {
        if !remove_path(source) {
            leftover = true;
        }
    }
    if !conflict {
        let _ = fs::remove_dir(from);
    }
    Ok(!conflict && !leftover && !from.exists())
}

/// 两棵树是否完全一致（目录结构 + 文件内容）。
///
/// 只在「目标已有同名项」时调用，用于判断那是不是上次迁移留下的完整副本。
/// 必须比内容而不只比大小：大小相同的不同文件是存在的，删错源就是数据丢失。
pub(crate) fn same_tree(from: &Path, to: &Path) -> io::Result<bool> {
    same_tree_at(from, to, 0)
}

fn same_tree_at(from: &Path, to: &Path, depth: usize) -> io::Result<bool> {
    if depth > MAX_COPY_DEPTH {
        // 宁可不认「已迁移」而保留双方，也不冒栈溢出的风险。
        return Ok(false);
    }
    let from_meta = fs::symlink_metadata(from)?;
    let to_meta = match fs::symlink_metadata(to) {
        Ok(meta) => meta,
        Err(_) => return Ok(false),
    };
    if is_reparse(&from_meta) || is_reparse(&to_meta) {
        return Ok(false);
    }
    if from_meta.is_dir() != to_meta.is_dir() {
        return Ok(false);
    }
    if !from_meta.is_dir() {
        if from_meta.len() != to_meta.len() {
            return Ok(false);
        }
        return same_file_content(from, to);
    }
    let mut expected = 0usize;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        expected += 1;
        if !same_tree_at(&entry.path(), &to.join(entry.file_name()), depth + 1)? {
            return Ok(false);
        }
    }
    let actual = fs::read_dir(to)?.filter(|entry| entry.is_ok()).count();
    Ok(expected == actual)
}

/// 逐块比较两个文件的内容。只在「目标已有同名项」时调用，正常迁移不会走到。
fn same_file_content(left: &Path, right: &Path) -> io::Result<bool> {
    let mut left = fs::File::open(left)?;
    let mut right = fs::File::open(right)?;
    let mut left_buf = [0u8; 64 * 1024];
    let mut right_buf = [0u8; 64 * 1024];
    loop {
        let left_len = read_block(&mut left, &mut left_buf)?;
        let right_len = read_block(&mut right, &mut right_buf)?;
        if left_len != right_len || left_buf[..left_len] != right_buf[..right_len] {
            return Ok(false);
        }
        if left_len == 0 {
            return Ok(true);
        }
    }
}

fn read_block(file: &mut fs::File, buffer: &mut [u8]) -> io::Result<usize> {
    use std::io::Read;

    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// staging 与目标同父目录 ⇒ 同卷，rename 必定是原子的。
///
/// 名字带应用专属前缀，避免误删用户恰好放在同一位置的同名目录。
fn staging_path(to: &Path) -> PathBuf {
    let name = to
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "data".to_string());
    to.with_file_name(format!("{name}.levitaire-migrating"))
}

/// 复制一棵目录树。遇到符号链接 / 联接点、层级过深一律放弃本次迁移：
/// 隔离区里可能存有 junction，跟随它会把目标整棵复制进来（自引用还会无限递归）。
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    copy_tree_at(from, to, 0)
}

fn copy_tree_at(from: &Path, to: &Path, depth: usize) -> io::Result<()> {
    if depth > MAX_COPY_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "目录层级过深，已停止迁移",
        ));
    }
    let meta = fs::symlink_metadata(from)?;
    if is_reparse(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "包含符号链接或联接点，已停止迁移",
        ));
    }
    if meta.is_dir() {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree_at(&entry.path(), &to.join(entry.file_name()), depth + 1)?;
        }
        return Ok(());
    }
    fs::copy(from, to)?;
    // Windows 的 CopyFile 会连只读属性一起复制；副本只读会让后续清理/覆盖失败。
    clear_readonly(to);
    Ok(())
}

/// 只读预扫描：与 [`copy_tree`] 相同的链接/深度限制，并逐文件确认可读。
///
/// 不复制任何数据。被独占、无权限的文件会让随后的复制必然失败；提前发现它，
/// 就能避免每次启动都把整个大目录重抄一遍再失败。
fn verify_tree(from: &Path) -> io::Result<()> {
    verify_tree_at(from, 0)
}

fn verify_tree_at(from: &Path, depth: usize) -> io::Result<()> {
    if depth > MAX_COPY_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "目录层级过深，已停止迁移",
        ));
    }
    let meta = fs::symlink_metadata(from)?;
    if is_reparse(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "包含符号链接或联接点，已停止迁移",
        ));
    }
    if meta.is_dir() {
        for entry in fs::read_dir(from)? {
            verify_tree_at(&entry?.path(), depth + 1)?;
        }
    } else {
        fs::File::open(from).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("文件无法读取（{error}）: {}", from.display()),
            )
        })?;
    }
    Ok(())
}

fn is_reparse(meta: &fs::Metadata) -> bool {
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

fn clear_readonly(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut permissions = meta.permissions();
        if permissions.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            let _ = fs::set_permissions(path, permissions);
        }
    }
}

/// 删除一项，返回是否已不存在。只读文件先清属性再删。
///
/// ⚠️ 这里的 `remove_dir_all` 只作用于两类路径：本函数自己创建的 staging，以及
/// 已被 [`copy_tree`] / [`same_tree`] 验证过**不含重解析点**的迁移源目录。
/// 不要在别处复用它删除未经校验的用户目录树。
fn remove_path(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            clear_readonly(path);
            fs::remove_dir_all(path).is_ok()
        }
        Ok(_) => {
            if fs::remove_file(path).is_ok() {
                return true;
            }
            clear_readonly(path);
            fs::remove_file(path).is_ok()
        }
        // 本来就不存在：对调用方而言与删除成功等价。
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        // 存在但连属性都读不出来（权限等）：不能当成已删除。
        Err(_) => false,
    }
}

/// 清空目录内容并删掉目录本身，返回旧目录是否已消失。
fn remove_children(from: &Path) -> bool {
    if let Ok(entries) = fs::read_dir(from) {
        for entry in entries.flatten() {
            remove_path(&entry.path());
        }
    }
    let _ = fs::remove_dir(from);
    !from.exists()
}

/// 目录是否已有内容（空目录不算）。
pub(crate) fn has_entries(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "levitaire-paths-{name}-{}-{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    /// 旧位置「确实不存在」不能靠 `exists()` 判断：父目录可访问才算 Absent。
    #[test]
    fn legacy_state_distinguishes_present_and_absent() {
        let root = scratch("legacy-state");
        assert!(matches!(
            legacy_state(&root.join("missing")),
            LegacyState::Absent
        ));
        fs::create_dir_all(root.join("present")).unwrap();
        assert!(matches!(
            legacy_state(&root.join("present")),
            LegacyState::Present
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn move_dir_relocates_nested_content_and_leaves_source_empty() {
        let root = scratch("move");
        let from = root.join("roaming").join("shelf").join("files");
        fs::create_dir_all(from.join("note-1")).unwrap();
        fs::write(from.join("a.png"), b"a").unwrap();
        fs::write(from.join("note-1").join("b.png"), b"b").unwrap();
        let to = root.join("local").join("shelf").join("files");

        // 直接覆盖跨卷的复制路径（migrate_dir 在同卷会先走 rename 快路径）。
        assert!(move_dir(&from, &to).unwrap());
        assert!(!from.exists(), "搬完后旧目录应已清空");
        assert_eq!(fs::read(to.join("a.png")).unwrap(), b"a");
        assert_eq!(fs::read(to.join("note-1").join("b.png")).unwrap(), b"b");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn existing_target_is_never_overwritten() {
        let root = scratch("merge");
        let from = root.join("old");
        let to = root.join("new");
        fs::create_dir_all(&from).unwrap();
        fs::create_dir_all(&to).unwrap();
        fs::write(from.join("same.txt"), b"old").unwrap();
        fs::write(from.join("only-old.txt"), b"keep").unwrap();
        fs::write(to.join("same.txt"), b"new").unwrap();

        assert!(!migrate_dir(&from, &to).unwrap(), "有同名项时不算全部搬完");
        assert_eq!(fs::read(to.join("same.txt")).unwrap(), b"new");
        assert_eq!(fs::read(to.join("only-old.txt")).unwrap(), b"keep");
        assert_eq!(
            fs::read(from.join("same.txt")).unwrap(),
            b"old",
            "未搬走的源文件必须保留"
        );
        assert!(
            !root.join("new.levitaire-migrating").exists(),
            "staging 必须清理干净"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// 上次迁移在「已改名、未删源」之间中断：下次启动确认内容一致后补删源，
    /// 旧数据才能真正离开 Roaming。
    #[test]
    fn identical_target_entries_allow_source_cleanup() {
        let root = scratch("converge");
        let from = root.join("old");
        let to = root.join("new");
        fs::create_dir_all(from.join("job-1")).unwrap();
        fs::create_dir_all(to.join("job-1")).unwrap();
        fs::write(from.join("job-1").join("a.bin"), b"same").unwrap();
        fs::write(to.join("job-1").join("a.bin"), b"same").unwrap();

        assert!(migrate_dir(&from, &to).unwrap(), "内容一致时应补删源并完成");
        assert!(!from.exists(), "旧数据必须离开 Roaming");
        assert_eq!(fs::read(to.join("job-1").join("a.bin")).unwrap(), b"same");
        let _ = fs::remove_dir_all(&root);
    }

    /// 复制中途失败时必须整体回滚：源一份都不删，目标既不留半成品也不留 staging。
    /// 用独占打开的文件模拟「被占用、复制读不出来」。
    #[cfg(windows)]
    #[test]
    fn failed_copy_rolls_back_and_keeps_every_source() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = scratch("rollback");
        let from = root.join("old");
        let to = root.join("new");
        fs::create_dir_all(&from).unwrap();
        fs::create_dir_all(&to).unwrap();
        fs::write(to.join("pre-existing.txt"), b"keep").unwrap();
        fs::write(from.join("a-ok.txt"), b"ok").unwrap();
        let locked = from.join("b-locked.txt");
        fs::write(&locked, b"locked").unwrap();
        let holder = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();

        assert!(merge_dir(&from, &to).is_err(), "复制失败必须返回错误");
        assert!(from.join("a-ok.txt").exists(), "源文件一份都不能删");
        assert!(locked.exists(), "源文件一份都不能删");
        assert_eq!(
            fs::read(to.join("pre-existing.txt")).unwrap(),
            b"keep",
            "目标原有内容不能动"
        );
        assert!(!to.join("a-ok.txt").exists(), "本次复制出的半成品应被回滚");
        assert!(
            !root.join("new.levitaire-migrating").exists(),
            "staging 必须清理干净"
        );

        drop(holder);
        let _ = fs::remove_dir_all(&root);
    }

    /// 目标不存在时，复制失败不能让「空目标」出现：否则调用方会把空目录当成
    /// 已迁移的位置，界面上已有数据会凭空消失。
    #[cfg(windows)]
    #[test]
    fn failed_first_migration_leaves_no_target_directory() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = scratch("no-target");
        let from = root.join("old");
        let to = root.join("new");
        fs::create_dir_all(&from).unwrap();
        let locked = from.join("locked.txt");
        fs::write(&locked, b"locked").unwrap();
        let holder = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();

        assert!(move_dir(&from, &to).is_err(), "复制失败必须返回错误");
        assert!(!to.exists(), "首次迁移失败后目标目录不能存在");
        assert!(locked.exists());

        drop(holder);
        let _ = fs::remove_dir_all(&root);
    }

    /// 复制路径（跨卷）不能跟随 junction；同卷 rename 则应把链接原样搬走。
    #[cfg(windows)]
    #[test]
    fn junction_is_refused_by_the_copy_path() {
        let root = scratch("junction");
        let real = root.join("real");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("secret.txt"), b"x").unwrap();
        let from = root.join("old");
        fs::create_dir_all(&from).unwrap();
        let link = from.join("link");
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .status()
            .expect("mklink 应可执行");
        assert!(status.success(), "测试环境应能创建 junction");

        // 跨卷时走复制：预扫描必须拒绝，且不产生任何复制。
        assert!(verify_tree(&from).is_err(), "复制路径必须拒绝 junction");

        // 同卷时整目录 rename：链接被原样搬走，目标内容不受影响。
        let to = root.join("new");
        assert!(migrate_dir(&from, &to).unwrap(), "同卷 rename 应成功");
        assert!(!from.exists(), "旧目录应已不在");
        assert!(to.join("link").exists(), "junction 应仍然可解析");
        assert!(real.join("secret.txt").exists(), "链接目标不能被复制或删除");

        // 先删链接本身再删目标，避免清理顺序影响断言。
        let _ = fs::remove_dir_all(&to);
        let _ = fs::remove_dir_all(&real);
        let _ = fs::remove_dir_all(&root);
    }
}
