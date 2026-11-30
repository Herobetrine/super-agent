//! Hidden per-turn Git refs. Capture and preview build a tree with a disposable
//! index. Restoring a file never checks out a ref or writes through the index.
mod capture_view;
use crate::db::{Q, Who, now};
use crate::safe_restore::{self as safe, Entry, Plan};
use crate::{Engine, workspaces};
use anyhow::{Context, Result, bail, ensure};
use capture_view::CaptureView;
use rusqlite::{Row, params};
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use std::{fs, io};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS turn_checkpoints(
 id INTEGER PRIMARY KEY, ticket INTEGER NOT NULL, job INTEGER NOT NULL, turn INTEGER NOT NULL,
 phase TEXT NOT NULL CHECK(phase IN ('start','end')), cwd TEXT NOT NULL, main_tree INTEGER NOT NULL,
 ref TEXT, commit_id TEXT, tree TEXT, state TEXT NOT NULL CHECK(state IN ('captured','skipped','failed','pending_prune','pruned')),
 reason TEXT, elapsed_ms INTEGER NOT NULL, created REAL NOT NULL, attempt INTEGER, ignored TEXT, common_dir TEXT, namespace TEXT);
CREATE TABLE IF NOT EXISTS checkpoint_overlaps(earlier INTEGER NOT NULL, later INTEGER NOT NULL, PRIMARY KEY(earlier,later));
CREATE INDEX IF NOT EXISTS checkpoint_overlap_later ON checkpoint_overlaps(later);
CREATE INDEX IF NOT EXISTS turn_checkpoints_turn ON turn_checkpoints(ticket,job,turn);
CREATE INDEX IF NOT EXISTS turn_checkpoints_retained ON turn_checkpoints(ticket,id) WHERE state='captured';
CREATE INDEX IF NOT EXISTS turn_checkpoints_pending ON turn_checkpoints(ticket,id) WHERE state='pending_prune';";

pub(crate) fn install_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    for (name, ty) in [
        ("attempt", "INTEGER"),
        ("ignored", "TEXT"),
        ("common_dir", "TEXT"),
        ("namespace", "TEXT"),
    ] {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('turn_checkpoints') WHERE name=?)",
            [name],
            |r| r.get(0),
        )?;
        if !exists {
            conn.execute_batch(&format!(
                "ALTER TABLE turn_checkpoints ADD COLUMN {name} {ty}"
            ))?;
        }
    }
    // SQLite cannot extend a CHECK in place. The caller owns the engine schema
    // transaction; keep the row IDs that preview and restore receipts reference.
    let ddl: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE name='turn_checkpoints'",
        [],
        |r| r.get(0),
    )?;
    if !ddl.contains("'pending_prune'") {
        conn.execute_batch("ALTER TABLE turn_checkpoints RENAME TO old_turn_checkpoints")?;
        conn.execute_batch(SCHEMA)?;
        let columns = "id,ticket,job,turn,phase,cwd,main_tree,ref,commit_id,tree,state,reason,elapsed_ms,created,attempt,ignored,common_dir,namespace";
        conn.execute_batch(&format!("INSERT INTO turn_checkpoints({columns}) SELECT {columns} FROM old_turn_checkpoints;
            DROP TABLE old_turn_checkpoints;
            UPDATE turn_checkpoints SET state='pending_prune' WHERE state='pruned' AND reason IS NOT NULL"))?;
        conn.execute_batch(SCHEMA)?;
    }
    conn.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS turn_checkpoints_attempt ON turn_checkpoints(attempt,phase) WHERE attempt IS NOT NULL")
}

const KEEP: i64 = 200;
const LIST_LIMIT: usize = 64 * 1024 * 1024;
const PUBLISHING: &str = "检查点引用发布待确认";

#[derive(Clone, Debug, Serialize)]
pub struct TurnCheckpoint {
    pub id: i64,
    pub ticket: i64,
    pub job: i64,
    pub turn: i64,
    pub attempt: Option<i64>,
    #[serde(skip)]
    ignored: Option<String>,
    #[serde(skip)]
    common_dir: Option<String>,
    pub namespace: Option<String>,
    pub phase: String,
    pub cwd: String,
    pub main_tree: bool,
    #[serde(rename = "ref")]
    pub reference: Option<String>,
    pub commit_id: Option<String>,
    pub tree: Option<String>,
    pub state: String,
    pub reason: Option<String>,
    pub elapsed_ms: i64,
    pub created: f64,
}

impl TurnCheckpoint {
    fn row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            ticket: r.get("ticket")?,
            job: r.get("job")?,
            turn: r.get("turn")?,
            attempt: r.get("attempt")?,
            ignored: r.get("ignored")?,
            common_dir: r.get("common_dir")?,
            namespace: r.get("namespace")?,
            phase: r.get("phase")?,
            cwd: r.get("cwd")?,
            main_tree: r.get("main_tree")?,
            reference: r.get("ref")?,
            commit_id: r.get("commit_id")?,
            tree: r.get("tree")?,
            state: r.get("state")?,
            reason: r.get("reason")?,
            elapsed_ms: r.get("elapsed_ms")?,
            created: r.get("created")?,
        })
    }

    fn who(&self) -> Who {
        Who {
            ticket: self.ticket,
            id: self.job,
            turn: self.turn,
        }
    }

    fn tree(&self) -> Result<&str> {
        ensure!(self.state == "captured", "检查点不可用");
        self.tree.as_deref().context("缺少检查点树")
    }

    fn reference(&self) -> Result<&str> {
        let saved = self.reference.as_deref().context("缺少检查点引用")?;
        ensure!(
            self.namespace
                .as_ref()
                .is_none_or(|ns| ns.len() == 32 && ns.bytes().all(|b| b.is_ascii_hexdigit()))
                && saved
                    == reference_name(
                        self.who(),
                        self.attempt,
                        &self.phase,
                        self.namespace.as_deref()
                    ),
            "检查点引用不匹配"
        );
        Ok(saved)
    }
}

fn reference_name(who: Who, attempt: Option<i64>, phase: &str, namespace: Option<&str>) -> String {
    let prefix = namespace.map(|ns| format!("{ns}/")).unwrap_or_default();
    let suffix = attempt.map(|id| format!("-a{id}")).unwrap_or_default();
    format!(
        "refs/sa/checkpoints/{prefix}t{}/j{}/{}{suffix}-{phase}",
        who.ticket, who.id, who.turn
    )
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct IgnoreEvidence {
    hidden: BTreeSet<String>,
    tracked: BTreeSet<String>,
    #[serde(default)]
    excluded: Option<BTreeSet<String>>,
}

fn path_key(path: &str) -> String {
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.to_string()
    }
}

struct Snapshot {
    tree: String,
    head: Option<String>,
    ignored: IgnoreEvidence,
    common: PathBuf,
}

struct Git<'a> {
    cwd: &'a Path,
    deadline: Option<Instant>,
    index: Option<PathBuf>,
}

impl<'a> Git<'a> {
    fn new(cwd: &'a Path, deadline: Instant) -> Self {
        Self {
            cwd,
            deadline: Some(deadline),
            index: None,
        }
    }

    fn query(cwd: &'a Path) -> Self {
        Self {
            cwd,
            deadline: None,
            index: None,
        }
    }

    fn run(&self, args: &[&str], cap: usize) -> Result<workspaces::CommandOutput> {
        self.input(args, cap, None)
    }

    fn input(
        &self,
        args: &[&str],
        cap: usize,
        input: Option<fs::File>,
    ) -> Result<workspaces::CommandOutput> {
        let deadline = self
            .deadline
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
        workspaces::checkpoint_git(
            self.cwd,
            args,
            self.index.as_deref(),
            deadline,
            cap,
            input,
        )
    }

    fn bytes(&self, args: &[&str], cap: usize) -> Result<Vec<u8>> {
        let result = self.run(args, cap)?;
        ensure!(result.ok, "Git 检查点命令失败（退出码 {:?}）", result.exit);
        Ok(result.output)
    }

    fn id(&self, args: &[&str]) -> Result<String> {
        let bytes = self.bytes(args, 128)?;
        object_id(&bytes)
    }

    fn snapshot(&self, data: &Path) -> Result<Snapshot> {
        safe::inspect_ancestors(self.cwd)?;
        #[cfg(windows)]
        let _cwd_pins = safe::pinned_directories(self.cwd)?;
        // A worktree .git file may legitimately identify shared Git metadata.
        // A reparse-point marker would redirect discovery before the scan.
        for parent in self.cwd.ancestors() {
            match fs::symlink_metadata(parent.join(".git")) {
                Ok(m) if safe::is_link(&m) => {
                    return Err(Skip("Git 工作树标记是重解析点或符号链接").into());
                }
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        // Do not create even the temporary index in a directory tracked by this repo.
        let repo = self.run(
            &[
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--git-common-dir",
                "--show-object-format",
                "--verify",
                "-q",
                "HEAD^{commit}",
            ],
            64 * 1024,
        )?;
        if !repo.ok && repo.output.is_empty() {
            return Err(Skip("当前目录不是 Git 工作树").into());
        }
        // --verify -q returns 1 for an unborn HEAD, after printing the layout.
        ensure!(repo.ok || repo.exit == Some(1), "Git HEAD 无法读取");
        let output = std::str::from_utf8(&repo.output)?;
        let mut lines = output.lines();
        let root = fs::canonicalize(lines.next().context("缺少 Git 根目录")?)?;
        let common = Path::new(lines.next().context("缺少 Git 目录")?);
        // Git provides the empty tree even in a newly initialized object store.
        // Its object ID is the repository hash of the bytes "tree 0\0".
        let empty = match lines.next() {
            Some("sha1") => "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            Some("sha256") => "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
            _ => bail!("无法确定 Git 对象格式"),
        };
        let head = if repo.ok {
            Some(object_id(
                lines.next().context("缺少 Git HEAD")?.as_bytes(),
            )?)
        } else {
            None
        };
        ensure!(lines.next().is_none(), "无法确定 Git 工作树路径");
        // info/attributes overrides even --attr-source. Fail closed instead of
        // storing converted bytes or running a repository-defined clean filter.
        match fs::metadata(common.join("info/attributes")) {
            Ok(m) if m.len() > 0 => {
                return Err(Skip("仓库 info/attributes 可能转换文件内容").into());
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let temp = fs::canonicalize(std::env::temp_dir())?;
        let outside = if temp.starts_with(&root) {
            fs::canonicalize(data)?
        } else {
            temp
        };
        ensure!(!outside.starts_with(&root), "临时索引必须位于仓库外");
        let temp = tempfile::tempdir_in(outside)?;
        let cwd = fs::canonicalize(self.cwd)?;
        let git = Git {
            index: Some(temp.path().join("index")),
            ..*self
        };

        git.bytes(&["read-tree", head.as_deref().unwrap_or("--empty")], 1024)?;
        // Seed ignored entries tracked only by the real index, including forced
        // adds and merge stages. add -A below takes their bytes from disk.
        let tracked = self.seed_ignored_tracked(&git, &root, &cwd, temp.path())?;
        // Inspect the private index once: record tracked directories (and
        // gitlinks) so the directory walk never prunes a directory that owns a
        // tracked path, and reuse the same listing to strip excluded entries.
        let cached = git.bytes(
            &["ls-files", "--stage", "--full-name", "-z", "--", "."],
            LIST_LIMIT,
        )?;
        let mut indexed_dirs = BTreeSet::new();
        for row in std::str::from_utf8(&cached)?.split_terminator('\0') {
            let (header, full_path) = row.split_once('\t').context("无效 Git 索引路径")?;
            let rel = relative_to(&root, &cwd, full_path)?;
            if header.starts_with("160000 ") {
                indexed_dirs.insert(path_key(&rel));
            }
            if let Some(parent) = Path::new(&rel).parent() {
                for ancestor in parent.ancestors() {
                    if let Some(text) = ancestor.to_str().filter(|s| !s.is_empty()) {
                        let key = path_key(&text.replace(std::path::MAIN_SEPARATOR, "/"));
                        if !indexed_dirs.insert(key) {
                            break;
                        }
                    }
                }
            }
        }
        let view = CaptureView::scan(
            &root,
            &cwd,
            data,
            &git,
            temp.path(),
            &indexed_dirs,
            self.deadline,
        )?;
        if !view.nested.is_empty() {
            self.seed_nested_gitlinks(&git, &root, &cwd, &view.nested, &tracked, temp.path())?;
        }
        let excluded_non_nested: BTreeSet<String> = view
            .excluded
            .iter()
            .map(|p| path_key(p))
            .filter(|k| !view.nested.contains(k))
            .collect();
        // Remove any entry under an excluded path (reparse point or --data) and
        // any former 160000 gitlink whose .git marker disappeared so Git sees
        // its files without ever staging excluded trees.
        let mut remove = Vec::new();
        for row in std::str::from_utf8(&cached)?.split_terminator('\0') {
            let (header, full_path) = row.split_once('\t').context("无效 Git 索引路径")?;
            let rel = relative_to(&root, &cwd, full_path)?;
            let norm = path_key(&rel);
            let is_excluded = !excluded_non_nested.is_empty()
                && Path::new(&norm)
                    .ancestors()
                    .filter_map(Path::to_str)
                    .any(|p| excluded_non_nested.contains(p));
            let flattened_gitlink =
                header.starts_with("160000 ") && !view.nested.contains(&norm);
            if is_excluded || flattened_gitlink {
                remove.extend_from_slice(full_path.as_bytes());
                remove.push(0);
            }
        }
        if !remove.is_empty() {
            let list = temp.path().join("remove-index");
            fs::write(&list, remove)?;
            let from_root = Git {
                cwd: &root,
                index: git.index.clone(),
                ..git
            };
            ensure!(
                from_root
                    .input(
                        &["update-index", "--force-remove", "-z", "--stdin"],
                        1024,
                        Some(fs::File::open(list)?)
                    )?
                    .ok,
                "无法清理检查点排除索引"
            );
        }

        // An empty attribute source prevents .gitattributes text/eol/encoding
        // and clean filters from converting the working bytes. .gitignore still applies.
        let attr_arg = format!("--attr-source={empty}");
        if view.excluded.is_empty() {
            git.bytes(&[&attr_arg, "add", "-A", "--", "."], 1024)?;
        } else {
            let pathspecs = temp.path().join("pathspecs");
            view.write_pathspecs(&pathspecs)?;
            let pathspec_arg = format!(
                "--pathspec-from-file={}",
                crate::services::strip_verbatim(pathspecs).display()
            );
            git.bytes(
                &[
                    "--no-literal-pathspecs",
                    &attr_arg,
                    "add",
                    "-A",
                    &pathspec_arg,
                    "--pathspec-file-nul",
                ],
                1024,
            )?;
        }
        // Everything still outside the staged snapshot is evidence of presence.
        // Omitting excludes here includes ignored files and empty directories;
        // --directory keeps whole untracked trees as a single prefix.
        let ignored = if view.excluded.is_empty() {
            git.bytes(
                &["ls-files", "--others", "--directory", "-z", "--", "."],
                LIST_LIMIT,
            )?
        } else {
            let exclude_args = view.exclude_args()?;
            let mut ls_args: Vec<&str> = vec![
                "--no-literal-pathspecs",
                "ls-files",
                "--others",
                "--directory",
                "-z",
                "--",
                ".",
            ];
            ls_args.extend(exclude_args.iter().map(String::as_str));
            git.bytes(&ls_args, LIST_LIMIT)?
        };
        let mut hidden = view.hidden;
        hidden.extend(
            std::str::from_utf8(&ignored)?
                .split_terminator('\0')
                .map(path_key),
        );
        let ignored = IgnoreEvidence {
            hidden,
            tracked,
            excluded: Some(view.excluded),
        };
        let tree = git.id(&["write-tree"])?;
        drop(view.guards);
        Ok(Snapshot {
            tree,
            head,
            ignored,
            common: common.to_owned(),
        })
    }

    fn seed_ignored_tracked(
        &self,
        private: &Git<'_>,
        root: &Path,
        cwd: &Path,
        temp: &Path,
    ) -> Result<BTreeSet<String>> {
        let staged = self.bytes(
            &[
                "ls-files",
                "--cached",
                "--ignored",
                "--exclude-standard",
                "--stage",
                "--full-name",
                "-z",
                "--",
                ".",
            ],
            LIST_LIMIT,
        )?;
        let mut tracked = BTreeSet::new();
        for entry in std::str::from_utf8(&staged)?.split_terminator('\0') {
            let (_, path) = entry.split_once('\t').context("无效 Git 索引路径")?;
            tracked.insert(path_key(&relative_to(root, cwd, path)?));
        }
        if !staged.is_empty() {
            import_index_info(private, root, temp, "tracked", &staged)?;
        }
        Ok(tracked)
    }

    fn seed_nested_gitlinks(
        &self,
        private: &Git<'_>,
        root: &Path,
        cwd: &Path,
        nested: &BTreeSet<String>,
        tracked: &BTreeSet<String>,
        temp: &Path,
    ) -> Result<()> {
        // A newly staged embedded repository can have a trusted gitlink in
        // the user's index before it reaches HEAD. Never resolve its own .git.
        let index = self.bytes(
            &["ls-files", "--stage", "--full-name", "-z", "--", "."],
            LIST_LIMIT,
        )?;
        let mut staged = Vec::new();
        for row in std::str::from_utf8(&index)?.split_terminator('\0') {
            let (header, path) = row.split_once('\t').context("无效 Git 索引路径")?;
            if header.starts_with("160000 ") && header.ends_with(" 0") {
                let norm = path_key(&relative_to(root, cwd, path)?);
                if nested.contains(&norm) && !tracked.contains(&norm) {
                    staged.extend_from_slice(row.as_bytes());
                    staged.push(0);
                }
            }
        }
        if !staged.is_empty() {
            import_index_info(private, root, temp, "nested-gitlinks", &staged)?;
        }
        Ok(())
    }
}

fn relative_to(root: &Path, cwd: &Path, full_path: &str) -> Result<String> {
    let full = root.join(full_path);
    let rel = full
        .strip_prefix(cwd)?
        .to_str()
        .context("无效工作区路径")?;
    Ok(rel.replace(std::path::MAIN_SEPARATOR, "/"))
}

fn import_index_info(
    private: &Git<'_>,
    root: &Path,
    temp: &Path,
    name: &str,
    staged: &[u8],
) -> Result<()> {
    let entries = temp.join(name);
    fs::write(&entries, staged)?;
    let from_root = Git {
        cwd: root,
        index: private.index.clone(),
        ..*private
    };
    let import = from_root.input(
        &["update-index", "-z", "--index-info"],
        1024,
        Some(fs::File::open(entries)?),
    )?;
    ensure!(import.ok, "无法读取已跟踪的忽略文件");
    Ok(())
}

fn object_id(bytes: &[u8]) -> Result<String> {
    let id = std::str::from_utf8(bytes)?.trim_end();
    ensure!(
        matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "无效 Git 对象标识"
    );
    Ok(id.into())
}

#[derive(Debug)]
struct Skip(&'static str);
impl std::fmt::Display for Skip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for Skip {}

pub(crate) fn capture(
    engine: &Engine,
    who: Who,
    cwd: &str,
    attempt: i64,
    phase: &str,
    started: Instant,
    deadline: Instant,
) -> Result<()> {
    let main_tree = engine.db().with(|q| {
        Ok(!q.exists(
            "SELECT 1 FROM job_workspaces WHERE job=? AND path=?",
            &[&who.id, &cwd],
        )?)
    })?;
    let git = Git::new(Path::new(cwd), deadline);
    let mut intent = None;
    let result = (|| -> Result<()> {
        let data = fs::canonicalize(engine.data_dir())?;
        let namespace = &crate::protocol::digest(data.to_str().context("无效数据目录路径")?)[..32];
        let reference = reference_name(who, Some(attempt), phase, Some(namespace));
        let Snapshot {
            tree,
            head,
            ignored,
            common,
        } = git.snapshot(engine.data_dir())?;
        let mut args = vec!["commit-tree", &tree];
        if let Some(parent) = head.as_deref() {
            args.extend(["-p", parent]);
        }
        let message = format!(
            "sa checkpoint t{} j{} turn {} {phase}\n\nExecution-attempt: {attempt}",
            who.ticket, who.id, who.turn
        );
        args.extend(["-m", &message]);
        let commit = git.id(&args)?;
        // Persist the intended object before publishing its ref. Opening the
        // journal after a crash can settle this row by observation alone.
        intent = Some(engine.db().tx(|q| q.insert(
            "INSERT INTO turn_checkpoints(ticket,job,turn,phase,cwd,main_tree,ref,commit_id,tree,state,reason,elapsed_ms,created,attempt,ignored,common_dir,namespace)
             VALUES(?,?,?,?,?,?,?,?,?,'failed',?,0,?,?,?,?,?)",
            &[&who.ticket,&who.id,&who.turn,&phase,&cwd,&main_tree,&reference,&commit,&tree,&PUBLISHING,&now(),&attempt,&serde_json::to_string(&ignored)?,&common.to_string_lossy().as_ref(),&namespace],
        ))?);
        // Creation only, and never follow a symbolic ref into a user's branch.
        let publish = git.bytes(&["update-ref", "--no-deref", &reference, &commit, ""], 1024);
        if publish.is_ok() && Instant::now() < deadline {
            return Ok(());
        }
        let timed_out = publish
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<io::Error>())
            .is_some_and(|e| e.kind() == io::ErrorKind::TimedOut);
        if !timed_out && publish.is_err() {
            return publish.map(|_| ());
        }
        // Termination can race the final rename. Remove only the exact object
        // prepared by this capture; never touch a different writer's ref.
        let cleanup = Git::new(Path::new(cwd), Instant::now() + Duration::from_secs(5));
        let observed = cleanup.run(&["rev-parse", "--verify", "-q", &reference], 128)?;
        if observed.ok && object_id(&observed.output)? == commit {
            let already_owned = engine.db().with(|q| {
                q.exists(
                "SELECT 1 FROM turn_checkpoints WHERE ref=? AND commit_id=? AND state='captured'",
                &[&reference, &commit])
            })?;
            if !already_owned {
                cleanup.bytes(
                    &["update-ref", "--no-deref", "-d", &reference, &commit],
                    1024,
                )?;
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "检查点超时").into())
    })();
    let (state, reason) = match result {
        Ok(()) => ("captured", None),
        Err(e) => {
            let timeout = e
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::TimedOut);
            (
                if e.is::<Skip>() || timeout {
                    "skipped"
                } else {
                    "failed"
                },
                Some(e.to_string()),
            )
        }
    };
    let elapsed = started.elapsed().as_millis() as i64;
    engine.db().tx(|q| {
        let id = match intent {
            Some(id) => {
                q.run("UPDATE turn_checkpoints SET state=?,reason=?,elapsed_ms=? WHERE id=?",
                    &[&state,&reason,&elapsed,&id])?;
                id
            }
            None => q.insert("INSERT INTO turn_checkpoints(ticket,job,turn,phase,cwd,main_tree,state,reason,elapsed_ms,created,attempt)
                VALUES(?,?,?,?,?,?,?,?,?,?,?)", &[&who.ticket,&who.id,&who.turn,&phase,&cwd,&main_tree,&state,&reason,&elapsed,&now(),&attempt])?,
        };
        log_capture(q, who, id, phase, state, elapsed, reason.as_deref())
    })?;
    prune(engine, who.ticket)
}

fn log_capture(
    q: &Q,
    who: Who,
    id: i64,
    phase: &str,
    state: &str,
    elapsed: i64,
    reason: Option<&str>,
) -> Result<()> {
    let mut data = json!({"id":id, "phase":phase, "state":state, "elapsed_ms":elapsed});
    if let Some(reason) = reason {
        data["reason"] = json!(reason);
    }
    q.log(
        who,
        if state == "captured" {
            "checkpoint.captured"
        } else {
            "checkpoint.skipped"
        },
        &data,
    )?;
    Ok(())
}

/// Settle interrupted ref publication or retention without replaying a capture.
pub(crate) fn recover(engine: &Engine) -> Result<()> {
    let pending = engine.db().with(|q| {
        let mut stmt = q
            .conn()
            .prepare("SELECT * FROM turn_checkpoints WHERE state='failed' AND reason=?")?;
        Ok(stmt
            .query_map([PUBLISHING], TurnCheckpoint::row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    for row in pending {
        let cwd = row
            .common_dir
            .as_deref()
            .map(Path::new)
            .filter(|p| p.is_dir())
            .unwrap_or(Path::new(&row.cwd));
        let git = Git::new(cwd, Instant::now() + Duration::from_secs(5));
        let observed = git.run(&["rev-parse", "--verify", "-q", row.reference()?], 128);
        let Ok(observed) = observed else { continue };
        if !observed.ok && observed.exit != Some(1) {
            continue;
        }
        let found = observed.ok && object_id(&observed.output).ok() == row.commit_id;
        let (state, reason) = if found {
            ("captured", None)
        } else {
            ("failed", Some("发布中断，引用未匹配预期提交"))
        };
        engine.db().tx(|q| {
            q.run(
                "UPDATE turn_checkpoints SET state=?, reason=? WHERE id=?",
                &[&state, &reason, &row.id],
            )?;
            log_capture(
                q,
                row.who(),
                row.id,
                &row.phase,
                state,
                row.elapsed_ms,
                reason,
            )
        })?;
    }
    let tickets = engine.db().with(|q| {
        let mut stmt = q.conn().prepare("SELECT ticket FROM turn_checkpoints WHERE state='captured' GROUP BY ticket HAVING count(*)>? UNION SELECT DISTINCT ticket FROM turn_checkpoints WHERE state='pending_prune'")?;
        Ok(stmt.query_map([KEEP], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()?)
    })?;
    for ticket in tickets {
        if let Err(error) = prune(engine, ticket) {
            eprintln!("工单 {ticket} 的检查点清理待重试：{error}");
        }
    }
    Ok(())
}

fn prune(engine: &Engine, ticket: i64) -> Result<()> {
    let old = engine.db().tx(|q| {
        q.run("UPDATE turn_checkpoints SET state='pending_prune' WHERE id IN (
            SELECT id FROM turn_checkpoints WHERE ticket=? AND state='captured' ORDER BY id DESC LIMIT -1 OFFSET ?)", &[&ticket, &KEEP])?;
        let mut stmt = q.conn().prepare(
            "SELECT * FROM turn_checkpoints WHERE ticket=? AND state='pending_prune' ORDER BY id",
        )?;
        Ok(stmt
            .query_map([ticket], TurnCheckpoint::row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    for point in old {
        let reason = prune_ref(engine, &point).err().map(|e| e.to_string());
        engine.db().tx(|q| {
            q.run(
                "UPDATE turn_checkpoints SET state=?,reason=?,ignored=NULL WHERE id=? AND state='pending_prune'",
                &[&if reason.is_none() { "pruned" } else { "pending_prune" }, &reason, &point.id],
            )
        })?;
        engine
            .checkpoint_previews()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&point.id);
    }
    Ok(())
}

fn prune_ref(engine: &Engine, point: &TurnCheckpoint) -> Result<()> {
    let reference = point.reference()?;
    let commit = point.commit_id.as_deref().context("缺少提交")?;
    let candidates = engine.db().with(|q| {
        let mut stmt = q.conn().prepare(
            "SELECT source FROM job_workspaces WHERE job=?1
            UNION SELECT cwd FROM tickets WHERE id=?2
            UNION SELECT cwd FROM turn_checkpoints WHERE common_dir=?3",
        )?;
        Ok(stmt
            .query_map(params![point.job, point.ticket, point.common_dir], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    let mut tried = BTreeSet::new();
    for dir in point
        .common_dir
        .iter()
        .chain([&point.cwd])
        .chain(&candidates)
    {
        if !tried.insert(dir) || !Path::new(dir).is_dir() {
            continue;
        }
        let git = Git::new(Path::new(dir), Instant::now() + Duration::from_secs(5));
        let Ok(layout) = git.bytes(
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            64 * 1024,
        ) else {
            continue;
        };
        let common = std::str::from_utf8(&layout)?.trim_end_matches(['\r', '\n']);
        let known_repo = if let Some(saved) = &point.common_dir {
            fs::canonicalize(saved)
                .is_ok_and(|p| fs::canonicalize(common).is_ok_and(|actual| p == actual))
        } else {
            // Without a recorded common directory a newly discovered parent
            // repository alone cannot establish that a legacy ref is gone.
            dir == &point.cwd && git.run(&["cat-file", "-e", commit], 1024)?.ok
        };
        let exists = || git.run(&["show-ref", "--exists", reference], 1024);
        if exists()?.exit == Some(2) {
            if known_repo {
                return Ok(());
            }
            continue;
        }
        let probe = git.run(&["rev-parse", "--verify", "-q", reference], 128)?;
        if probe.ok && object_id(&probe.output)? == commit {
            // Save the confirmed repository before deleting a legacy ref. A
            // restart can then distinguish absence from the wrong repository.
            if !known_repo || point.common_dir.is_none() {
                engine.db().tx(|q| q.run("UPDATE turn_checkpoints SET common_dir=? WHERE id=? AND state='pending_prune'", &[&common, &point.id]))?;
            }
            let deletion = git.bytes(&["update-ref", "--no-deref", "-d", reference, commit], 1024);
            if exists()?.exit == Some(2) {
                return Ok(());
            }
            deletion?;
            bail!("检查点引用删除后仍存在");
        }
    }
    bail!("无法在原仓库确认或删除检查点引用")
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    Added,
    Modified,
    Deleted,
}

#[derive(Clone, Debug, Serialize)]
pub struct PathChange {
    pub path: String,
    pub status: ChangeStatus,
    pub checkpoint_size: Option<u64>,
    pub current_size: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CheckpointPreview {
    pub token: String,
    pub checkpoint: i64,
    pub files: Vec<PathChange>,
    pub external_changes: Vec<PathChange>,
    pub excluded_paths: BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub enum RestoreScope {
    Paths(Vec<String>),
    AuthoredPaths,
}

#[derive(Debug, Serialize)]
pub struct RestoreReceipt {
    pub checkpoint: i64,
    pub paths: Vec<String>,
    pub records: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RestoreError {
    MainTreeWholeTree,
    Changed,
    WriterRunning,
    UnauthorizedPath,
    PreviewRequired,
}
impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MainTreeWholeTree => "主工作树只能按选定文件恢复",
            Self::Changed => "预览后内容已变化，请重新预览",
            Self::WriterRunning => "目录正在执行写入任务或维护操作",
            Self::UnauthorizedPath => "文件不属于此次预览中可恢复的路径",
            Self::PreviewRequired => "请先预览检查点",
        })
    }
}
impl std::error::Error for RestoreError {}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Blob {
    id: String,
    mode: String,
    size: Option<u64>,
}

#[derive(Clone)]
struct FilePair {
    checkpoint: Option<Blob>,
    current: Option<Blob>,
}

pub(crate) struct BoundPreview {
    token: String,
    expires: Instant,
    latest: i64,
    files: BTreeMap<String, FilePair>,
}

impl BoundPreview {
    fn confirms(&self, token: &str, at: Instant) -> bool {
        self.token == token && at < self.expires
    }
}

pub(crate) type Previews = Mutex<HashMap<i64, BoundPreview>>;

impl Git<'_> {
    fn changed(&self, a: &str, b: &str) -> Result<Vec<String>> {
        if a == b {
            return Ok(vec![]);
        }
        let bytes = self.bytes(
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--relative",
                "--no-renames",
                "--name-only",
                "-z",
                a,
                b,
                "--",
                ".",
            ],
            LIST_LIMIT,
        )?;
        Ok(std::str::from_utf8(&bytes)?
            .split_terminator('\0')
            .map(str::to_owned)
            .collect())
    }

    fn overlapping_changes(
        &self,
        start: &TurnCheckpoint,
        end: &TurnCheckpoint,
        peer_start: &TurnCheckpoint,
        peer_end: &TurnCheckpoint,
    ) -> Result<BTreeSet<String>> {
        let mut paths: BTreeSet<_> = self
            .changed(peer_start.tree()?, peer_end.tree()?)?
            .into_iter()
            .collect();
        // Include net changes within the intersection too: a peer can revert
        // its own change after our snapshot. The journal orders the boundaries.
        let left = if peer_start.id > start.id {
            peer_start
        } else {
            start
        };
        let right = if peer_end.id < end.id { peer_end } else { end };
        if left.id < right.id && (left.id != peer_start.id || right.id != peer_end.id) {
            paths.extend(self.changed(left.tree()?, right.tree()?)?);
        }
        Ok(paths)
    }

    fn files(&self, tree: &str) -> Result<BTreeMap<String, Blob>> {
        let bytes = self.bytes(&["ls-tree", "-rlz", tree, "--", "."], LIST_LIMIT)?;
        let mut map = BTreeMap::new();
        for row in std::str::from_utf8(&bytes)?.split_terminator('\0') {
            let (header, path) = row.split_once('\t').context("无效 Git 树路径")?;
            let fields: Vec<_> = header.split_ascii_whitespace().collect();
            let [mode, _, id, size] = fields.as_slice() else {
                bail!("无效 Git 树记录")
            };
            let size = if *size == "-" {
                None
            } else {
                Some(size.parse()?)
            };
            map.insert(
                path.to_owned(),
                Blob {
                    id: object_id(id.as_bytes())?,
                    mode: (*mode).into(),
                    size,
                },
            );
        }
        Ok(map)
    }
}

impl Engine {
    /// Chronological journal, including skipped captures and pruned references.
    pub fn turn_checkpoints(&self, ticket: i64) -> Result<Vec<TurnCheckpoint>> {
        self.db().with(|q| {
            let mut stmt = q
                .conn()
                .prepare("SELECT * FROM turn_checkpoints WHERE ticket=? ORDER BY id")?;
            Ok(stmt
                .query_map([ticket], TurnCheckpoint::row)?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    fn checkpoint(&self, id: i64) -> Result<TurnCheckpoint> {
        self.db().with(|q| {
            Ok(q.conn().query_row(
                "SELECT * FROM turn_checkpoints WHERE id=?",
                [id],
                TurnCheckpoint::row,
            )?)
        })
    }

    /// Bind the current file identities for a subsequent restore on this engine.
    /// A path touched both in and between turns is reported as external.
    pub fn checkpoint_preview(&self, checkpoint_id: i64) -> Result<CheckpointPreview> {
        let point = self.checkpoint(checkpoint_id)?;
        let baseline = point.tree()?;
        let cwd = Path::new(&point.cwd);
        let git = Git::query(cwd);
        let snapshot = git.snapshot(self.data_dir())?;
        let current = snapshot.tree;
        let history = self.db().with(|q| {
            let mut stmt = q.conn().prepare(
                "SELECT * FROM turn_checkpoints WHERE ticket=? AND cwd=? AND id>=? ORDER BY id",
            )?;
            Ok(stmt
                .query_map(
                    params![point.ticket, point.cwd, point.id],
                    TurnCheckpoint::row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let latest = history.last().context("检查点记录不存在")?.id;
        let mut changed_ignore_dirs = BTreeSet::new();
        let mut authored = BTreeSet::new();
        let mut external = BTreeSet::new();
        let mut starts = HashMap::new();
        let mut intervals = Vec::new();
        for row in &history {
            let Some(key) = row.attempt else { continue };
            if row.phase == "start" && row.state == "captured" {
                starts.insert(key, row);
            } else if let Some(start) = starts.remove(&key)
                && row.phase == "end"
                && row.state == "captured"
            {
                intervals.push((start, row));
            }
        }
        intervals.sort_by_key(|(start, _)| start.id);
        let mut exclusions = snapshot.ignored;
        let mut excluded_paths = exclusions.excluded.take().unwrap_or_default();
        let mut verified = BTreeSet::new();
        for row in &history {
            if let Some(saved) = &row.ignored {
                let evidence: IgnoreEvidence = serde_json::from_str(saved)?;
                exclusions.hidden.extend(evidence.hidden);
                exclusions.tracked.extend(evidence.tracked);
                // Pre-upgrade trees cannot distinguish ordinary content from
                // bytes obtained by traversing a junction. Keep them viewable.
                if let Some(paths) = evidence.excluded {
                    verified.insert(row.id);
                    excluded_paths.extend(paths);
                }
            }
        }
        let mut last_end = &point;
        for (start, end) in intervals {
            let changed = git.changed(start.tree()?, end.tree()?)?;
            if !changed.is_empty() {
                excluded_paths.extend(
                    git.files(start.tree()?)?
                        .into_iter()
                        .filter(|(_, b)| b.mode == "160000")
                        .map(|(p, _)| p),
                );
                // Historical exclude rules need not survive a rewrite. Without a
                // matching rule set, additions in that subtree stay external.
                for name in &changed {
                    if let Some(parent) = Path::new(name).parent()
                        && Path::new(name)
                            .file_name()
                            .is_some_and(|f| f == ".gitignore")
                    {
                        changed_ignore_dirs.insert(path_key(&parent.to_string_lossy()));
                    }
                }
                if verified.contains(&start.id) && verified.contains(&end.id) {
                    self.exclude_overlaps(&git, start, end, &changed, &mut external)?;
                    authored.extend(changed);
                } else {
                    external.extend(changed);
                }
            }
            if last_end.id < start.id {
                external.extend(git.changed(last_end.tree()?, start.tree()?)?);
            }
            if end.id > last_end.id {
                last_end = end;
            }
        }
        external.extend(git.changed(last_end.tree()?, &current)?);
        let before = git.files(baseline)?;
        let after = git.files(&current)?;
        let previous_directories: BTreeSet<_> = before
            .keys()
            .flat_map(|p| Path::new(p).ancestors().skip(1))
            .filter_map(Path::to_str)
            .map(path_key)
            .collect();
        excluded_paths.extend(
            before
                .iter()
                .filter(|(_, b)| b.mode == "160000")
                .map(|(p, _)| p.clone()),
        );
        let token: String = self.db().with(|q| {
            Ok(q.conn()
                .query_row("SELECT lower(hex(randomblob(32)))", [], |r| r.get(0))?)
        })?;
        let excluded_keys: BTreeSet<_> = excluded_paths.iter().map(|p| path_key(p)).collect();
        let mut preview = CheckpointPreview {
            excluded_paths,
            token: token.clone(),
            checkpoint: checkpoint_id,
            files: vec![],
            external_changes: vec![],
        };
        let mut bindings = BTreeMap::new();
        for path in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            let old = before.get(path);
            let new = after.get(path);
            if old == new {
                continue;
            }
            let status = match (old, new) {
                (None, _) => ChangeStatus::Added,
                (_, None) => ChangeStatus::Deleted,
                _ => ChangeStatus::Modified,
            };
            let change = PathChange {
                path: path.clone(),
                status,
                checkpoint_size: old.and_then(|b| b.size),
                current_size: new.and_then(|b| b.size),
            };
            // Ignored directories are collapsed by Git. Absence from the tree
            // alone says nothing about bytes that existed under one of them.
            let key = path_key(path);
            let hidden = Path::new(&key)
                .ancestors()
                .filter_map(Path::to_str)
                .any(|p| {
                    excluded_keys.contains(p)
                        || exclusions.hidden.contains(p)
                        || exclusions.hidden.contains(&format!("{p}/"))
                        || (old.is_none() && changed_ignore_dirs.contains(p))
                })
                || (old.is_none()
                    && (exclusions.tracked.contains(&key) || previous_directories.contains(&key)));
            if point.attempt.is_some()
                && verified.contains(&point.id)
                && !hidden
                && authored.contains(path)
                && !external.contains(path)
            {
                bindings.insert(
                    path.clone(),
                    FilePair {
                        checkpoint: old.cloned(),
                        current: new.cloned(),
                    },
                );
                preview.files.push(change);
            } else {
                preview.external_changes.push(change);
            }
        }
        let mut cache = self
            .checkpoint_previews()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let issued = Instant::now();
        cache.retain(|_, previous| issued < previous.expires);
        cache.insert(
            checkpoint_id,
            BoundPreview {
                token,
                expires: issued + Duration::from_secs(300),
                latest,
                files: bindings,
            },
        );
        Ok(preview)
    }

    fn exclude_overlaps(
        &self,
        git: &Git<'_>,
        start: &TurnCheckpoint,
        end: &TurnCheckpoint,
        changed: &[String],
        external: &mut BTreeSet<String>,
    ) -> Result<()> {
        let peers = self.db().with(|q| {
            let mut stmt = q.conn().prepare(
                "SELECT earlier FROM checkpoint_overlaps WHERE later=?1
                UNION ALL SELECT later FROM checkpoint_overlaps WHERE earlier=?1",
            )?;
            let attempts = stmt
                .query_map([start.attempt], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut rows = q.conn().prepare(
                "SELECT * FROM turn_checkpoints WHERE attempt=? AND state='captured' ORDER BY id",
            )?;
            Ok(attempts
                .into_iter()
                .map(|id| {
                    rows.query_map([id], TurnCheckpoint::row)?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        for peer in peers {
            if let [a, b] = peer.as_slice()
                && a.phase == "start"
                && b.phase == "end"
                && a.cwd == start.cwd
                && b.cwd == start.cwd
                && let Ok(suspect) = git.overlapping_changes(start, end, a, b)
            {
                external.extend(changed.iter().filter(|p| suspect.contains(*p)).cloned());
                continue;
            }
            // Missing, unreadable, active or differently rooted snapshots
            // cannot bound the peer's contribution.
            external.extend(changed.iter().cloned());
            break;
        }
        Ok(())
    }

    /// Apply a selection from the latest preview of this checkpoint. Commits and
    /// rollback records are per file. Callers can downcast errors to RestoreError.
    pub fn checkpoint_restore(
        &self,
        checkpoint_id: i64,
        scope: RestoreScope,
        token: &str,
    ) -> Result<RestoreReceipt> {
        if token.is_empty() {
            return Err(RestoreError::PreviewRequired.into());
        }
        let point = self.checkpoint(checkpoint_id)?;
        point.tree()?;
        if point.main_tree && matches!(scope, RestoreScope::AuthoredPaths) {
            return Err(RestoreError::MainTreeWholeTree.into());
        }
        let _lease = self.checkpoint_lease(&point.cwd)?;
        self.db().with(|q| {
            ensure!(q.exists("SELECT 1 FROM tickets WHERE id=? AND writes<>0 AND permission_profile<>'readonly'", &[&point.ticket])?, "工单缺少写权限");
            Ok(())
        })?;
        // Serialize confirmation with publication of a superseding preview.
        let mut cache = self
            .checkpoint_previews()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (latest, selected) = {
            let preview = cache
                .get(&checkpoint_id)
                .filter(|p| p.confirms(token, Instant::now()))
                .ok_or(RestoreError::PreviewRequired)?;
            let paths: BTreeSet<_> = match scope {
                RestoreScope::Paths(paths) => paths.into_iter().collect(),
                RestoreScope::AuthoredPaths => preview.files.keys().cloned().collect(),
            };
            let selected = paths
                .into_iter()
                .map(|p| {
                    let pair = preview
                        .files
                        .get(&p)
                        .ok_or(RestoreError::UnauthorizedPath)?;
                    Ok((p, pair.clone()))
                })
                .collect::<Result<Vec<_>>>()?;
            (preview.latest, selected)
        };
        let unchanged = self.db().with(|q| {
            Ok(!q.exists(
                "SELECT 1 FROM turn_checkpoints WHERE ticket=? AND cwd=? AND id>?",
                &[&point.ticket, &point.cwd, &latest],
            )?)
        })?;
        if !unchanged {
            return Err(RestoreError::Changed.into());
        }
        let root = fs::canonicalize(&point.cwd)?;
        safe::inspect_ancestors(Path::new(&point.cwd))?;
        let git = Git::query(&root);
        let layout = git.bytes(
            &[
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--git-dir",
                "--git-common-dir",
            ],
            64 * 1024,
        )?;
        let mut dirs = std::str::from_utf8(&layout)?.lines();
        let repo = fs::canonicalize(dirs.next().context("缺少 Git 根目录")?)?;
        let private = fs::canonicalize(dirs.next().context("缺少工作树 Git 目录")?)?;
        let common = fs::canonicalize(dirs.next().context("缺少公共 Git 目录")?)?;
        ensure!(
            root.starts_with(&repo) && dirs.next().is_none(),
            "无法确认检查点工作树"
        );
        if !point.main_tree {
            let managed = self
                .data_dir()
                .join("workspaces")
                .join(format!("job-{}", point.job));
            ensure!(fs::canonicalize(managed)? == root, "隔离工作树目录已变化");
            ensure!(
                root == repo && private != common,
                "目标不再是隔离 Git 工作树"
            );
        }
        let reference = point.reference()?;
        let commit = point.commit_id.as_deref().context("检查点缺少提交")?;
        ensure!(
            git.id(&["rev-parse", "--verify", reference])? == commit,
            "检查点引用已变化"
        );
        // Preflight the entire selection before the first write. apply_with
        // also rechecks bytes through the exclusive handle immediately before mutation.
        let checked = selected
            .into_iter()
            .map(|(path, pair)| {
                let expected = expected(&git, &path, &pair)?;
                Ok((path, pair, expected))
            })
            .collect::<Result<Vec<_>>>()?;
        let store = safe::store_dir(self.data_dir(), &repo)?;
        safe::inspect_ancestors(&store)?;
        fs::create_dir_all(&store)?;
        let mut receipt = RestoreReceipt {
            checkpoint: checkpoint_id,
            paths: vec![],
            records: vec![],
        };
        let result: Result<()> = checked.into_iter().try_for_each(|(path, pair, expected)| {
            let record = restore_file(
                &git,
                &store,
                &point,
                &path,
                pair.checkpoint.as_ref(),
                expected,
            )
            .with_context(|| {
                format!(
                    "恢复 {path} 失败（此前已恢复 {} 个文件），回执目录 {}",
                    receipt.paths.len(),
                    store.display()
                )
            })?;
            receipt.paths.push(path);
            receipt.records.push(record.path);
            Ok(())
        });
        if result.is_ok() || !receipt.paths.is_empty() {
            self.db().tx(|q| {
                q.log(point.who(), "checkpoint.restored", &json!({"checkpoint":checkpoint_id,"paths":receipt.paths,"main_tree":point.main_tree}))?;
                Ok(())
            })?;
        }
        result?;
        cache.remove(&checkpoint_id);
        Ok(receipt)
    }
}

fn restore_file(
    git: &Git<'_>,
    store: &Path,
    point: &TurnCheckpoint,
    path: &str,
    blob: Option<&Blob>,
    expected: Entry,
) -> Result<safe::Receipt> {
    let commit = point.commit_id.as_deref().context("缺少检查点提交")?;
    let bytes = if blob.is_some() {
        git.bytes(
            &["cat-file", "blob", &format!("{commit}:./{path}")],
            safe::FILE_CAP,
        )?
    } else {
        Vec::new()
    };
    let target = blob.map(|_| Entry {
        size: bytes.len(),
        hash: safe::digest(&bytes),
        kind: "file".into(),
        executable: false,
    });
    let plan = Plan {
        root: git.cwd.to_owned(),
        store: store.to_owned(),
        path: path.into(),
        expected,
        target,
        bytes,
        captured: point.reference()?.into(),
    };
    safe::apply_with(plan, || json!(now()), || Ok(()))
}

fn expected(git: &Git<'_>, path: &str, pair: &FilePair) -> Result<Entry> {
    safe::safe_relative(path)?;
    safe::inspect_ancestors(&git.cwd.join(path))?;
    for b in [&pair.current, &pair.checkpoint].into_iter().flatten() {
        ensure!(
            matches!(b.mode.as_str(), "100644" | "100755"),
            "无法恢复链接、子模块或特殊文件"
        );
        ensure!(
            b.size.is_some_and(|n| n <= safe::FILE_CAP as u64),
            "文件超过安全恢复上限"
        );
    }
    let (actual, current) = safe::read_file(git.cwd, path)?;
    let matches = if let Some(blob) = &pair.current {
        actual.kind == "file"
            && blob.size == Some(actual.size as u64)
            && current == git.bytes(&["cat-file", "blob", &blob.id], safe::FILE_CAP)?
    } else {
        actual.kind == "missing"
    };
    if !matches {
        return Err(RestoreError::Changed.into());
    }
    Ok(actual)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_checkpoint_rows_survive_the_additive_upgrade() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE turn_checkpoints(id INTEGER PRIMARY KEY,ticket INTEGER,job INTEGER,turn INTEGER,
            phase TEXT,cwd TEXT,main_tree INTEGER,ref TEXT,commit_id TEXT,tree TEXT,state TEXT,reason TEXT,elapsed_ms INTEGER,created REAL);
            INSERT INTO turn_checkpoints VALUES(17,1,2,3,'start','project',1,'refs/sa/checkpoints/t1/j2/3-start','commit','tree','captured',NULL,0,1)")?;
        install_schema(&db)?;
        install_schema(&db)?;
        let old = db.query_row("SELECT * FROM turn_checkpoints", [], TurnCheckpoint::row)?;
        assert_eq!(old.id, 17);
        assert!(old.attempt.is_none() && old.ignored.is_none());
        assert_eq!(old.reference()?, "refs/sa/checkpoints/t1/j2/3-start");
        Ok(())
    }

    #[test]
    fn upgrade_requeues_only_unconfirmed_ref_deletions() -> Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(
            &SCHEMA
                .replace("'pending_prune',", "")
                .replace(", namespace TEXT", ""),
        )?;
        db.execute_batch("INSERT INTO turn_checkpoints(id,ticket,job,turn,phase,cwd,main_tree,state,elapsed_ms,created,reason)
            VALUES (7,1,1,1,'start','project',1,'pruned',0,0,'lock held'),
                   (8,1,1,1,'end','project',1,'pruned',0,0,NULL)")?;
        install_schema(&db)?;
        install_schema(&db)?;
        let mut query = db.prepare("SELECT id,state,reason FROM turn_checkpoints ORDER BY id")?;
        let rows = query
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            rows,
            [
                (7, "pending_prune".into(), Some("lock held".into())),
                (8, "pruned".into(), None)
            ]
        );
        Ok(())
    }

    #[test]
    fn preview_token_expires_at_its_deadline() {
        let issued = Instant::now();
        let preview = BoundPreview {
            token: "confirmed".into(),
            latest: 1,
            files: BTreeMap::new(),
            expires: issued + Duration::from_secs(300),
        };
        assert!(preview.confirms("confirmed", issued));
        assert!(!preview.confirms("different", issued));
        assert!(!preview.confirms("confirmed", preview.expires));
    }

    #[test]
    fn snapshot_preserves_raw_bytes_in_an_unborn_sha256_repository() -> Result<()> {
        let project = tempfile::tempdir()?;
        let git = Git::query(project.path());
        git.bytes(&["init", "-q", "--object-format=sha256"], 1024)?;
        fs::write(project.path().join(".gitattributes"), "*.txt text\n")?;
        fs::write(project.path().join("a.txt"), b"line\r\n")?;

        let Snapshot { tree, head, .. } = git.snapshot(tempfile::tempdir()?.path())?;
        assert!(head.is_none());
        assert_eq!(tree.len(), 64);
        assert_eq!(
            git.bytes(&["cat-file", "blob", &format!("{tree}:a.txt")], 1024)?,
            b"line\r\n"
        );
        assert!(!project.path().join(".git/index").try_exists()?);
        Ok(())
    }
}
