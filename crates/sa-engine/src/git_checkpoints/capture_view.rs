//! Git stages a private view. Directory enumeration never descends through a
//! reparse point, and Git never resolves a content path in the live work tree.
use super::{Git, LIST_LIMIT, Skip, path_key};
use crate::safe_restore;
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(super) struct CaptureView {
    pub root: PathBuf,
    pub scope: PathBuf,
    pub excluded: BTreeSet<String>,
    pub nested: BTreeSet<String>,
    files: BTreeMap<String, PathBuf>,
    // Keep every scanned directory pinned until all selected leaves have been
    // opened without following links. Git subsequently reads only private copies.
    guards: Vec<File>,
}

fn budget(deadline: Option<Instant>) -> Result<()> {
    if deadline.is_some_and(|end| Instant::now() >= end) {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "检查点超时").into());
    }
    Ok(())
}

fn open_regular(path: &Path, directory: bool) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // OPEN_REPARSE_POINT | BACKUP_SEMANTICS; deny both replacement and
        // changing the reparse tag for the lifetime of this read handle.
        opts.share_mode(1).custom_flags(0x0020_0000 | 0x0200_0000);
    }
    #[cfg(unix)]
    let named = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    ensure!(!safe_restore::is_link(&named), "捕获期间路径变为符号链接");
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    ensure!(
        !safe_restore::is_link(&meta)
            && if directory {
                meta.is_dir()
            } else {
                meta.is_file()
            },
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

fn copy_regular(src: &Path, dst: &Path, deadline: Option<Instant>) -> Result<()> {
    let mut source = open_regular(src, false)?;
    let mut out = File::create(dst)?;
    let mut block = [0; 64 * 1024];
    loop {
        budget(deadline)?;
        let count = source.read(&mut block)?;
        if count == 0 {
            break;
        }
        out.write_all(&block[..count])?;
    }
    #[cfg(unix)]
    fs::set_permissions(dst, source.metadata()?.permissions())?;
    Ok(())
}

fn name(path: &Path) -> Result<String> {
    Ok(path
        .to_str()
        .context("无效工作区路径")?
        .replace(std::path::MAIN_SEPARATOR, "/"))
}

impl CaptureView {
    fn pin(&mut self, dir: &Path) -> Result<PathBuf> {
        let file = open_regular(dir, true)?;
        // Unix permits renaming an open directory. Address descendants through
        // the held descriptor, never through the replaceable original name.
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

    pub fn build(
        root: &Path,
        cwd: &Path,
        data: &Path,
        temp: &Path,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let data = fs::canonicalize(data)?;
        let prefix = cwd.strip_prefix(root)?;
        if data.starts_with(root) && cwd.starts_with(&data) {
            return Err(Skip("捕获目录位于应用数据目录中").into());
        }
        let data_relative = data.strip_prefix(cwd).ok().map(name).transpose()?;
        let data_key = data_relative.as_deref().map(path_key);
        let mirror = temp.join("worktree");
        let scope = mirror.join(prefix);
        fs::create_dir_all(&scope)?;
        let mut view = Self {
            root: mirror,
            scope,
            excluded: data_relative.into_iter().collect(),
            nested: BTreeSet::new(),
            files: BTreeMap::new(),
            guards: Vec::new(),
        };
        // Keep ignore rules inherited from the containing repository when the
        // ticket covers only a subdirectory.
        let mut dir = view.pin(root)?;
        let mut mirror_dir = view.root.clone();
        for component in prefix.components() {
            let ignore = dir.join(".gitignore");
            match fs::symlink_metadata(&ignore) {
                Ok(m) if m.is_file() && !safe_restore::is_link(&m) => {
                    copy_regular(&ignore, &mirror_dir.join(".gitignore"), deadline)?;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            dir = view.pin(&dir.join(component))?;
            mirror_dir.push(component);
        }

        let mut pending = vec![(dir, PathBuf::new())];
        while let Some((parent, base)) = pending.pop() {
            budget(deadline)?;
            for entry in fs::read_dir(parent)? {
                budget(deadline)?;
                let entry = entry?;
                if entry.file_name().eq_ignore_ascii_case(".git") {
                    continue;
                }
                let path = entry.path();
                let rel = base.join(entry.file_name());
                let key = name(&rel)?;
                let dest = view.scope.join(&rel);
                if data_key.as_deref() == Some(&path_key(&key)) {
                    view.excluded.insert(key);
                    continue;
                }
                let meta = fs::symlink_metadata(&path)?;
                if safe_restore::is_link(&meta) {
                    view.excluded.insert(key);
                } else if meta.is_dir() {
                    let pinned = view.pin(&path)?;
                    fs::create_dir(dest)?;
                    match fs::symlink_metadata(pinned.join(".git")) {
                        Ok(_) => {
                            view.nested.insert(path_key(&key));
                            view.excluded.insert(key);
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            pending.push((pinned, rel))
                        }
                        Err(e) => return Err(e.into()),
                    }
                } else if meta.is_file() {
                    if entry.file_name().eq_ignore_ascii_case(".gitignore") {
                        copy_regular(&path, &dest, deadline)?;
                    }
                    view.files.insert(key, path);
                } else {
                    view.excluded.insert(key);
                }
            }
        }
        Ok(view)
    }

    // check-ignore needs directory structure and ignore files only. Ask Git
    // about all literal leaf names in one batch, including names absent from
    // the private work tree. Only eligible leaves ever get a content file.
    pub fn materialize(
        &self,
        git: &Git<'_>,
        temp: &Path,
        indexed: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>> {
        let list = temp.join("working-paths");
        let mut names = io::BufWriter::new(File::create(&list)?);
        for path in self.files.keys() {
            budget(git.deadline)?;
            names.write_all(b"./")?;
            names.write_all(path.as_bytes())?;
            names.write_all(&[0])?;
        }
        names.flush()?;
        drop(names);
        // Git rejects literal magic for check-ignore. Every name above starts with "./".
        let result = git.input(
            &[
                "--no-literal-pathspecs",
                "check-ignore",
                "--no-index",
                "--stdin",
                "-z",
            ],
            LIST_LIMIT,
            Some(File::open(list)?),
        )?;
        ensure!(
            result.ok || result.exit == Some(1),
            "无法确认工作目录忽略规则"
        );
        let mut hidden = BTreeSet::new();
        for field in std::str::from_utf8(&result.output)?.split_terminator('\0') {
            let path = field.strip_prefix("./").context("无效 Git 忽略路径")?;
            let key = path_key(path);
            if !indexed.contains(&key) {
                hidden.insert(key);
            }
        }
        for (path, source) in &self.files {
            if !hidden.contains(&path_key(path))
                && !Path::new(path)
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(".gitignore"))
            {
                copy_regular(source, &self.scope.join(path), git.deadline)?;
            }
        }
        Ok(hidden)
    }
}
