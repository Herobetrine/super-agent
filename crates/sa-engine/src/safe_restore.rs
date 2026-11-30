//! File identity checks and durable Windows restore used by both checkpoint sources.
use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
pub const FILE_CAP: usize = 4 * 1024 * 1024;
pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn validate_path(path: &str) -> Result<()> {
    ensure!(!path.is_empty() && !path.contains('\0'), "无效文件路径");
    ensure!(
        Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "文件路径越出项目目录"
    );
    ensure!(
        path.split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.eq_ignore_ascii_case(".git")),
        "无效项目文件路径"
    );
    #[cfg(windows)]
    ensure!(!path.contains(['\\', ':']), "无效 Windows 项目文件路径");
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: String,
    pub hash: String,
    pub size: usize,
    pub executable: bool,
}

impl Entry {
    pub fn fingerprint(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.kind, self.hash, self.size, self.executable
        )
    }
    pub fn value(&self) -> Value {
        json!({"kind": self.kind, "sha256": self.hash, "size": self.size, "executable": self.executable})
    }
}

pub fn read_file(root: &Path, path: &str) -> Result<(Entry, Vec<u8>)> {
    validate_path(path)?;
    let full = root.join(path);
    // Check the resolved parent before opening a regular file. A leaf symlink
    // is captured as its target text and is never followed.
    let mut parent = full.parent().ok_or_else(|| anyhow!("无效父目录"))?;
    while !parent.exists() {
        parent = parent.parent().ok_or_else(|| anyhow!("无法解析父目录"))?;
    }
    ensure!(
        fs::canonicalize(parent)?.starts_with(root),
        "文件父目录链接指向项目外部"
    );
    let meta = match fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                Entry {
                    kind: "missing".into(),
                    hash: digest(&[]),
                    size: 0,
                    executable: false,
                },
                Vec::new(),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let (kind, bytes) = if meta.file_type().is_symlink() {
        let target = fs::read_link(&full)?;
        let target = target
            .to_str()
            .ok_or_else(|| anyhow!("链接目标不是 UTF-8"))?;
        ("symlink", target.as_bytes().to_vec())
    } else {
        ensure!(meta.is_file(), "目录、子模块或特殊文件无法捕获为文件检查点");
        ensure!(
            meta.len() <= FILE_CAP as u64,
            "文件超过 4 MiB，未读取完整内容"
        );
        ensure!(
            fs::canonicalize(&full)?.starts_with(root),
            "文件链接指向项目外部"
        );
        let mut bytes = Vec::new();
        fs::File::open(&full)?
            .take(FILE_CAP as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= FILE_CAP, "文件读取期间超过 4 MiB");
        let after = fs::symlink_metadata(&full)?;
        ensure!(
            after.is_file()
                && !after.file_type().is_symlink()
                && fs::canonicalize(&full)?.starts_with(root),
            "读取期间文件路径发生变化"
        );
        ensure!(
            meta.len() == after.len() && meta.modified()? == after.modified()?,
            "读取期间文件内容发生变化"
        );
        ("file", bytes)
    };
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    let entry = Entry {
        kind: kind.into(),
        hash: digest(&bytes),
        size: bytes.len(),
        executable,
    };
    Ok((entry, bytes))
}

pub fn read_bounded(path: &Path, cap: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= cap, "文件超过读取上限");
    Ok(bytes)
}

pub fn store_dir(data: &Path, root: &Path) -> Result<PathBuf> {
    let data = fs::canonicalize(data).context("无法解析应用数据目录")?;
    ensure!(!data.starts_with(root), "检查点数据目录必须位于项目外部");
    let root_text = root.to_str().ok_or_else(|| anyhow!("项目路径不是 UTF-8"))?;
    Ok(data.join("review").join(digest(root_text.as_bytes())))
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub root: PathBuf,
    pub store: PathBuf,
    pub path: String,
    pub expected: Entry,
    pub target: Option<Entry>,
    pub bytes: Vec<u8>,
    pub captured: String,
}

#[derive(Debug)]
pub struct Receipt {
    pub path: PathBuf,
}

pub fn unfinished(store: &Path) -> Result<Vec<PathBuf>> {
    let mut pending = vec![];
    let entries = match fs::read_dir(store) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(pending),
        Err(e) => return Err(e.into()),
    };
    for entry in entries.take(10_000) {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with("restore-") {
            continue;
        }
        let path = entry.path();
        inspect_ancestors(&path)?;
        if !path.join("intent.json").exists() {
            continue;
        }
        let result = read_bounded(&path.join("result.json"), 16 * 1024)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if !result.as_ref().is_some_and(|value| {
            matches!(value["state"].as_str(), Some("committed" | "rolled_back"))
        }) {
            pending.push(path);
        }
    }
    Ok(pending)
}

pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Refuse links in every existing ancestor, including junctions on Windows.
pub fn inspect_ancestors(path: &Path) -> Result<()> {
    for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => ensure!(
                !is_link(&meta),
                "恢复路径包含链接或重解析点：{}",
                ancestor.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub fn safe_relative(path: &str) -> Result<()> {
    validate_path(path)?;
    // Win32 aliases must not reach .git or an alternate stream/device.
    ensure!(
        path.split('/').all(|part| {
            let upper = part.split('.').next().unwrap_or("").to_ascii_uppercase();
            !part.ends_with(['.', ' '])
                && !part.contains([':', '\\'])
                && !matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !(upper.len() == 4
                    && (upper.starts_with("COM") || upper.starts_with("LPT"))
                    && upper.as_bytes()[3].is_ascii_digit())
        }),
        "恢复路径包含 Windows 保留名称"
    );
    Ok(())
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

pub fn record(dir: &Path, name: &str, data: Value) -> Result<()> {
    write_new(&dir.join(name), &serde_json::to_vec_pretty(&data)?)
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    #[repr(C)]
    struct FileInfo {
        attrs: u32,
        times: [u32; 6],
        volume: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(handle: *mut c_void, info: *mut FileInfo) -> i32;
        fn SetFileInformationByHandle(
            handle: *mut c_void,
            class: i32,
            info: *const c_void,
            size: u32,
        ) -> i32;
    }

    pub fn directory(path: &Path) -> Result<File> {
        // Denying FILE_SHARE_DELETE pins the directory identity while allowing
        // ordinary file reads/writes inside it. OPEN_REPARSE_POINT never follows
        // a junction that appeared between inspection and open.
        let file = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
            .open(path)?;
        let meta = file.metadata()?;
        ensure!(meta.is_dir() && !is_link(&meta), "恢复父目录不是普通目录");
        Ok(file)
    }

    pub fn file(path: &Path, create: bool) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(create)
            .access_mode(0xC001_0000) // GENERIC_READ | GENERIC_WRITE | DELETE
            .share_mode(0)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(path)?;
        // CREATE_NEW plus the pinned parent guarantees a newly created regular
        // file. Return its ownership immediately so every later failure can
        // remove it through this handle and is recorded by the transaction.
        if create {
            return Ok(file);
        }
        let mut info = FileInfo {
            attrs: 0,
            times: [0; 6],
            volume: 0,
            size_high: 0,
            size_low: 0,
            links: 0,
            index_high: 0,
            index_low: 0,
        };
        // SAFETY: file owns a valid kernel handle and info has the Win32 layout.
        ensure!(
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0,
            "无法检查恢复文件身份：{}",
            std::io::Error::last_os_error()
        );
        ensure!(
            info.attrs & (0x400 | 0x10) == 0 && info.links == 1,
            "暂不恢复链接、重解析点、目录或硬链接文件"
        );
        Ok(file)
    }

    pub fn delete(file: &File) -> Result<()> {
        let delete: u8 = 1;
        // SAFETY: FileDispositionInfo (4) takes a FILE_DISPOSITION_INFO BOOLEAN.
        ensure!(
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    4,
                    (&delete as *const u8).cast(),
                    std::mem::size_of::<u8>() as u32,
                )
            } != 0,
            "无法删除恢复文件：{}",
            std::io::Error::last_os_error()
        );
        Ok(())
    }
}

pub(crate) fn pinned_directories(path: &Path) -> Result<Vec<File>> {
    #[cfg(windows)]
    {
        let mut ancestors: Vec<_> = path
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        ancestors.reverse();
        ancestors.into_iter().map(platform::directory).collect()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        anyhow::bail!("检查点恢复目前仅支持已验证的 Windows 文件句柄实现")
    }
}

fn file_bytes(file: &mut File) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = vec![];
    file.take(FILE_CAP as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= FILE_CAP, "当前文件超过恢复上限");
    Ok(bytes)
}

fn overwrite(file: &mut File, bytes: &[u8]) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all()?;
    ensure!(file_bytes(file)? == bytes, "恢复后内容校验失败");
    Ok(())
}

/// The injected check exercises failure after mutation without global state.
pub fn apply_with(
    plan: Plan,
    timestamp: impl Fn() -> Value,
    after_write: impl FnOnce() -> Result<()>,
) -> Result<Receipt> {
    #[cfg(not(windows))]
    {
        let _ = (plan, timestamp, after_write);
        anyhow::bail!("检查点恢复目前仅支持 Windows");
    }
    #[cfg(windows)]
    {
        safe_relative(&plan.path)?;
        ensure!(
            plan.root.is_absolute() && plan.store.is_absolute(),
            "恢复目录必须为绝对路径"
        );
        ensure!(
            !plan.store.starts_with(&plan.root),
            "恢复备份必须位于项目外部"
        );
        if let Some(target) = &plan.target {
            ensure!(
                target.kind == "file"
                    && target.size == plan.bytes.len()
                    && target.hash == digest(&plan.bytes),
                "恢复对象内容损坏"
            );
        }
        let mut guards = pinned_directories(&plan.root)?;
        guards.extend(pinned_directories(&plan.store)?);
        let full = plan.root.join(&plan.path);
        inspect_ancestors(&full)?;
        // Pin existing descendants before any mutation. Missing directories
        // are created individually only after the durable intent is written.
        let mut parent = plan.root.clone();
        let parts: Vec<_> = Path::new(&plan.path).components().collect();
        let mut missing_dirs = vec![];
        for component in &parts[..parts.len() - 1] {
            parent.push(component.as_os_str());
            match fs::symlink_metadata(&parent) {
                Ok(_) => guards.push(platform::directory(&parent)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    missing_dirs.push(parent.clone())
                }
                Err(e) => return Err(e.into()),
            }
        }
        let mut opened = if plan.expected.kind == "file" {
            Some(platform::file(&full, false).map_err(|e| {
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    anyhow!(crate::RestoreError::Changed)
                } else {
                    e
                }
            })?)
        } else {
            None
        };
        let before = if let Some(file) = &mut opened {
            file_bytes(file)?
        } else {
            if !matches!(fs::symlink_metadata(&full), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                return Err(
                    anyhow!(crate::RestoreError::Changed).context("预览后文件已被创建，请重新预览")
                );
            }
            vec![]
        };
        if plan.expected.size != before.len() || plan.expected.hash != digest(&before) {
            return Err(crate::RestoreError::Changed.into());
        }
        let dir = tempfile::Builder::new()
            .prefix("restore-")
            .tempdir_in(&plan.store)?
            .keep();
        guards.push(platform::directory(&dir)?);
        write_new(&dir.join("before.bin"), &before)?;
        write_new(&dir.join("target.bin"), &plan.bytes)?;
        record(
            &dir,
            "intent.json",
            json!({"version":1,"state":"prepared","root":plan.root,
            "path":plan.path,"captured":plan.captured,"before":plan.expected.value(),
            "target":plan.target.as_ref().map(Entry::value),"created_directories":missing_dirs,
            "started":timestamp()}),
        )?;
        let mut created_dirs = vec![];
        let mut created_file = false;
        let mut mutated = false;
        let result = (|| -> Result<()> {
            for path in &missing_dirs {
                fs::create_dir(path)?;
                created_dirs.push(path.clone());
                guards.push(platform::directory(path)?);
            }
            if opened.is_none() {
                // create_new rejects an editor's file created after the preview.
                opened = Some(platform::file(&full, true).map_err(|e| {
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists)
                    {
                        anyhow!(crate::RestoreError::Changed)
                    } else {
                        e
                    }
                })?);
                created_file = true;
            }
            let file = opened.as_mut().ok_or_else(|| anyhow!("未打开恢复文件"))?;
            if plan.target.is_some() {
                mutated = true;
                overwrite(file, &plan.bytes)?;
                after_write()?;
            } else {
                after_write()?;
                platform::delete(file)?;
                mutated = true;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let rollback = if let Some(file) = &mut opened {
                if created_file {
                    platform::delete(file)
                } else if mutated {
                    overwrite(file, &before)
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            };
            drop(opened);
            drop(guards);
            // Only empty directories created by this operation are removed.
            let mut cleanup_errors = vec![];
            for path in created_dirs.iter().rev() {
                if let Err(e) = fs::remove_dir(path) {
                    cleanup_errors.push(e.to_string());
                }
            }
            let state = if rollback.is_ok() && cleanup_errors.is_empty() {
                "rolled_back"
            } else {
                "recovery_required"
            };
            let saved = record(
                &dir,
                "result.json",
                json!({"state":state,"error":error.to_string(),
                "rollback_error":rollback.err().map(|e|e.to_string()),"cleanup_errors":cleanup_errors}),
            );
            let detail = format!(
                "恢复失败（{state}）：{error:#}。备份与回执：{}{}",
                dir.display(),
                saved
                    .err()
                    .map(|e| format!("；结果回执写入失败：{e}"))
                    .unwrap_or_default()
            );
            return Err(error.context(detail));
        }
        drop(opened);
        record(
            &dir,
            "result.json",
            json!({"state":"committed","completed":timestamp()}),
        )
        .with_context(|| {
            format!(
                "文件已恢复，结果回执写入失败；原始备份与 intent 保留于 {}",
                dir.display()
            )
        })?;
        Ok(Receipt { path: dir })
    }
}
