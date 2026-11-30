//! Scan the live working tree without ever traversing reparse points, nested
//! repositories, ignored subtrees, or the app data directory. Visited
//! directories stay pinned while Git reads from the work tree using literal
//! exclude pathspecs, avoiding any full-tree file copy.
use super::{Git, LIST_LIMIT, Skip, path_key};
use crate::safe_restore;
use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(super) struct CaptureView {
    pub excluded: BTreeSet<String>,
    pub nested: BTreeSet<String>,
    pub hidden: BTreeSet<String>,
    // Keep every scanned directory pinned until Git finishes staging so an
    // existing directory cannot be deleted, renamed, or turned into a junction.
    pub(super) guards: Vec<File>,
}

fn budget(deadline: Option<Instant>) -> Result<()> {
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "检查点超时").into());
    }
    Ok(())
}

fn open_dir(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // OPEN_REPARSE_POINT | BACKUP_SEMANTICS; deny write/delete/reparse swap
        // on the directory handle itself while allowing Git to read files inside.
        opts.share_mode(1).custom_flags(0x0020_0000 | 0x0200_0000);
    }
    #[cfg(unix)]
    let named = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    ensure!(!safe_restore::is_link(&named), "捕获期间路径变为符号链接");
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    ensure!(
        !safe_restore::is_link(&meta) && meta.is_dir(),
        "捕获期间路径类型已变化"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            named.dev() == meta.dev() && named.ino() == meta.ino(),
            "捕获期间路径已变化"
        );
    }
    Ok(file)
}

fn name(path: &Path) -> Result<String> {
    Ok(path
        .to_str()
        .context("无效工作区路径")?
        .replace(std::path::MAIN_SEPARATOR, "/"))
}

fn is_plain_file(entry: &fs::DirEntry, path: &Path) -> Result<Option<bool>> {
    // On Windows, symlink_metadata is required to detect arbitrary reparse
    // points (FILE_ATTRIBUTE_REPARSE_POINT) beyond standard symlinks/junctions.
    let meta = fs::symlink_metadata(path)?;
    let _ = entry;
    if safe_restore::is_link(&meta) {
        Ok(None)
    } else if meta.is_dir() {
        Ok(Some(true))
    } else if meta.is_file() {
        Ok(Some(false))
    } else {
        Ok(None)
    }
}

impl CaptureView {
    fn pin(&mut self, dir: &Path) -> Result<PathBuf> {
        let file = open_dir(dir)?;
        #[cfg(unix)]
        let path = {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/dev/fd/{}", file.as_raw_fd()))
        };
        #[cfg(not(unix))]
        let path = dir.to_owned();
        self.guards.push(file);
        Ok(path)
    }

    pub fn scan(
        root: &Path,
        cwd: &Path,
        data: &Path,
        git: &Git<'_>,
        temp: &Path,
        indexed_dirs: &BTreeSet<String>,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let data = fs::canonicalize(data)?;
        let prefix = cwd.strip_prefix(root)?;
        if data.starts_with(root) && cwd.starts_with(&data) {
            return Err(Skip("捕获目录位于应用数据目录中").into());
        }
        let data_relative = data.strip_prefix(cwd).ok().map(name).transpose()?;
        let data_key = data_relative.as_deref().map(path_key);
        let mut view = Self {
            excluded: data_relative.into_iter().collect(),
            nested: BTreeSet::new(),
            hidden: BTreeSet::new(),
            guards: Vec::new(),
        };
        let mut dir = view.pin(root)?;
        for component in prefix.components() {
            dir = view.pin(&dir.join(component))?;
        }

        let mut level = vec![(dir, PathBuf::new())];
        while !level.is_empty() {
            budget(deadline)?;
            let mut dirs = Vec::new();
            for (parent, base) in level {
                for entry in fs::read_dir(&parent)? {
                    budget(deadline)?;
                    let entry = entry?;
                    if entry.file_name().eq_ignore_ascii_case(".git") {
                        continue;
                    }
                    let path = entry.path();
                    let rel = base.join(entry.file_name());
                    let key = name(&rel)?;
                    let norm = path_key(&key);
                    if data_key.as_deref() == Some(norm.as_str()) {
                        view.excluded.insert(key);
                        continue;
                    }
                    match is_plain_file(&entry, &path)? {
                        None => {
                            view.excluded.insert(key);
                        }
                        Some(true) => dirs.push((path, rel, key, norm)),
                        Some(false) => {}
                    }
                }
            }
            let checkable: Vec<usize> = dirs
                .iter()
                .enumerate()
                .filter(|(_, (_, _, _, norm))| !indexed_dirs.contains(norm))
                .map(|(i, _)| i)
                .collect();
            let mut ignored = BTreeSet::new();
            if !checkable.is_empty() {
                let list = temp.join("check-dirs");
                let mut names = io::BufWriter::new(File::create(&list)?);
                for &i in &checkable {
                    budget(deadline)?;
                    names.write_all(b"./")?;
                    names.write_all(dirs[i].2.as_bytes())?;
                    names.write_all(b"/\0")?;
                }
                names.flush()?;
                drop(names);
                // Git rejects literal magic for check-ignore. Every name starts with "./".
                let result = git.input(
                    &[
                        "--no-literal-pathspecs",
                        "check-ignore",
                        "--no-index",
                        "--stdin",
                        "-z",
                    ],
                    LIST_LIMIT,
                    Some(File::open(&list)?),
                )?;
                ensure!(
                    result.ok || result.exit == Some(1),
                    "无法确认工作目录忽略规则"
                );
                for field in std::str::from_utf8(&result.output)?.split_terminator('\0') {
                    let path = field
                        .strip_prefix("./")
                        .context("无效 Git 忽略路径")?
                        .trim_end_matches('/');
                    let norm = path_key(path);
                    view.hidden.insert(format!("{norm}/"));
                    ignored.insert(norm);
                }
            }
            let mut next = Vec::new();
            for (path, rel, key, norm) in dirs {
                if ignored.contains(&norm) {
                    continue;
                }
                let pinned = view.pin(&path)?;
                match fs::symlink_metadata(pinned.join(".git")) {
                    Ok(_) => {
                        view.nested.insert(norm);
                        view.excluded.insert(key);
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => next.push((pinned, rel)),
                    Err(e) => return Err(e.into()),
                }
            }
            level = next;
        }
        Ok(view)
    }

    pub fn write_pathspecs(&self, path: &Path) -> Result<()> {
        let mut out = io::BufWriter::new(File::create(path)?);
        out.write_all(b".\0")?;
        for excluded in &self.excluded {
            out.write_all(b":(exclude,literal)")?;
            out.write_all(excluded.as_bytes())?;
            out.write_all(&[0])?;
        }
        out.flush()?;
        Ok(())
    }

    pub fn exclude_args(&self) -> Result<Vec<String>> {
        let mut args = Vec::with_capacity(self.excluded.len());
        let mut total = 0usize;
        for excluded in &self.excluded {
            let spec = format!(":(exclude,literal){excluded}");
            total += spec.len() + 1;
            if total > 16 * 1024 {
                return Err(Skip("检查点排除路径过多").into());
            }
            args.push(spec);
        }
        Ok(args)
    }
}
