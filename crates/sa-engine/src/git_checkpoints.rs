//! Hidden per-turn Git refs. Capture and preview build a tree with a disposable
//! index. Restoring a file never checks out a ref or writes through the index.
use crate::db::{Q, Who, now};
use crate::safe_restore::{self as safe, Entry, Plan};
use crate::{Engine, workspaces};
use anyhow::{Context, Result, bail, ensure};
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
 ref TEXT, commit_id TEXT, tree TEXT, state TEXT NOT NULL CHECK(state IN ('captured','skipped','failed','pruned')),
 reason TEXT, elapsed_ms INTEGER NOT NULL, created REAL NOT NULL);
CREATE INDEX IF NOT EXISTS turn_checkpoints_turn ON turn_checkpoints(ticket,job,turn);
CREATE INDEX IF NOT EXISTS turn_checkpoints_retained ON turn_checkpoints(ticket,id) WHERE state='captured';";

const KEEP: i64 = 200;
const LIST_LIMIT: usize = 64 * 1024 * 1024;
const PUBLISHING: &str = "检查点引用发布待确认";

#[derive(Clone, Debug, Serialize)]
pub struct TurnCheckpoint {
    pub id: i64,
    pub ticket: i64,
    pub job: i64,
    pub turn: i64,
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
            saved == reference_name(self.who(), &self.phase),
            "检查点引用不匹配"
        );
        Ok(saved)
    }
}

fn reference_name(who: Who, phase: &str) -> String {
    format!(
        "refs/sa/checkpoints/t{}/j{}/{}-{phase}",
        who.ticket, who.id, who.turn
    )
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
        let deadline = self
            .deadline
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
        workspaces::checkpoint_git(self.cwd, args, self.index.as_deref(), deadline, cap)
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

    fn snapshot(&self, data: &Path) -> Result<(String, Option<String>)> {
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
            Some(object_id(lines.next().context("缺少 Git HEAD")?.as_bytes())?)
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
        ensure!(!outside.starts_with(root), "临时索引必须位于仓库外");
        let temp = tempfile::tempdir_in(outside)?;
        let git = Git {
            index: Some(temp.path().join("index")),
            ..*self
        };
        git.bytes(&["read-tree", head.as_deref().unwrap_or("--empty")], 1024)?;
        // An empty attribute source prevents .gitattributes text/eol/encoding
        // and clean filters from converting the working bytes. .gitignore still applies.
        git.bytes(
            &[&format!("--attr-source={empty}"), "add", "-A", "--", "."],
            1024,
        )?;
        Ok((git.id(&["write-tree"])?, head))
    }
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
    phase: &str,
    started: Instant,
    deadline: Instant,
) -> Result<()> {
    let (main_tree, previous) = engine.db().with(|q| {
        let isolated = q.exists("SELECT 1 FROM job_workspaces WHERE job=? AND path=?", &[&who.id, &cwd])?;
        let previous = q.one(
            "SELECT cwd,commit_id FROM turn_checkpoints WHERE job=? AND state='captured' ORDER BY id DESC LIMIT 1",
            &[&who.id])?.map(|r| (crate::db::str_of(&r,"cwd").to_owned(), crate::db::str_of(&r,"commit_id").to_owned()));
        Ok((!isolated, previous))
    })?;
    let git = Git::new(Path::new(cwd), deadline);
    let reference = reference_name(who, phase);
    let mut intent = None;
    let result = (|| -> Result<()> {
        let (tree, head) = git.snapshot(engine.data_dir())?;
        let mut args = vec!["commit-tree", &tree];
        // A redirected job can still be in the same object database.
        let parent = match &previous {
            Some((prior_cwd, id))
                if prior_cwd == cwd
                    || git
                        .run(&["cat-file", "-e", &format!("{id}^{{commit}}")], 128)?
                        .ok =>
            {
                Some(id.as_str())
            }
            _ => head.as_deref(),
        };
        if let Some(parent) = parent {
            args.extend(["-p", parent]);
        }
        let message = format!(
            "sa checkpoint t{} j{} turn {} {phase}",
            who.ticket, who.id, who.turn
        );
        args.extend(["-m", &message]);
        let commit = git.id(&args)?;
        // Persist the intended object before publishing its ref. Opening the
        // journal after a crash can settle this row by observation alone.
        intent = Some(engine.db().tx(|q| q.insert(
            "INSERT INTO turn_checkpoints(ticket,job,turn,phase,cwd,main_tree,ref,commit_id,tree,state,reason,elapsed_ms,created)
             VALUES(?,?,?,?,?,?,?,?,?,'failed',?,0,?)",
            &[&who.ticket,&who.id,&who.turn,&phase,&cwd,&main_tree,&reference,&commit,&tree,&PUBLISHING,&now()],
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
            None => q.insert("INSERT INTO turn_checkpoints(ticket,job,turn,phase,cwd,main_tree,state,reason,elapsed_ms,created)
                VALUES(?,?,?,?,?,?,?,?,?,?)", &[&who.ticket,&who.id,&who.turn,&phase,&cwd,&main_tree,&state,&reason,&elapsed,&now()])?,
        };
        log_capture(q, who, id, phase, state, elapsed, reason.as_deref())
    })?;
    if state == "captured" {
        prune(engine, who.ticket)?;
    }
    Ok(())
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
        let git = Git::new(Path::new(&row.cwd), Instant::now() + Duration::from_secs(5));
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
        let mut stmt = q.conn().prepare("SELECT ticket FROM turn_checkpoints WHERE state='captured' GROUP BY ticket HAVING count(*)>?")?;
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
    let old = engine.db().with(|q| {
        let mut stmt = q.conn().prepare(
            "SELECT * FROM turn_checkpoints WHERE ticket=? AND state='captured'
            ORDER BY id DESC LIMIT -1 OFFSET ?",
        )?;
        Ok(stmt
            .query_map(params![ticket, KEEP], TurnCheckpoint::row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    for point in old.into_iter().rev() {
        // A removed isolated worktree still shares the main repository's refs.
        let fallback = engine.db().with(|q| {
            Ok(q.one(
                "SELECT coalesce(w.source,t.cwd) AS source FROM tickets t
                 LEFT JOIN job_workspaces w ON w.job=? WHERE t.id=?",
                &[&point.job, &point.ticket],
            )?
            .and_then(|r| r["source"].as_str().map(PathBuf::from)))
        })?;
        let cwd = Path::new(&point.cwd);
        let cwd = if cwd.is_dir() {
            cwd
        } else {
            fallback.as_deref().unwrap_or(cwd)
        };
        let git = Git::new(cwd, Instant::now() + Duration::from_secs(5));
        let reference = point.reference()?;
        let commit = point.commit_id.as_deref().context("缺少提交")?;
        if git
            .bytes(&["update-ref", "--no-deref", "-d", reference, commit], 1024)
            .is_err()
        {
            // A crash (or another ticket capture's pruning pass) can separate
            // deletion from the journal update. Only accept a confirmed missing ref.
            let probe = git.run(&["rev-parse", "--verify", "-q", reference], 128)?;
            ensure!(probe.exit == Some(1), "待清理的检查点引用已改变或不可读取");
        }
        engine.db().tx(|q| {
            q.run(
                "UPDATE turn_checkpoints SET state='pruned' WHERE id=? AND state='captured'",
                &[&point.id],
            )?;
            Ok(())
        })?;
        engine
            .checkpoint_previews()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&point.id);
    }
    Ok(())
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
    pub checkpoint: i64,
    pub files: Vec<PathChange>,
    pub external_changes: Vec<PathChange>,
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
    latest: i64,
    files: BTreeMap<String, FilePair>,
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
        let (current, _) = git.snapshot(self.data_dir())?;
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
        let mut authored = BTreeSet::new();
        let mut external = BTreeSet::new();
        let mut starts = HashMap::new();
        let mut intervals = Vec::new();
        for row in &history {
            let key = (row.job, row.turn);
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
        let mut last_end = &point;
        for (start, end) in intervals {
            authored.extend(git.changed(start.tree()?, end.tree()?)?);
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
        let mut preview = CheckpointPreview {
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
            if authored.contains(path) && !external.contains(path) {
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
        self.checkpoint_previews()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                checkpoint_id,
                BoundPreview {
                    latest,
                    files: bindings,
                },
            );
        Ok(preview)
    }

    /// Apply a selection from the latest preview of this checkpoint. Commits and
    /// rollback records are per file. Callers can downcast errors to RestoreError.
    pub fn checkpoint_restore(
        &self,
        checkpoint_id: i64,
        scope: RestoreScope,
    ) -> Result<RestoreReceipt> {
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
        let (latest, selected) = {
            let cache = self
                .checkpoint_previews()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let preview = cache
                .get(&checkpoint_id)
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
    fn snapshot_preserves_raw_bytes_in_an_unborn_sha256_repository() -> Result<()> {
        let project = tempfile::tempdir()?;
        let git = Git::query(project.path());
        git.bytes(&["init", "-q", "--object-format=sha256"], 1024)?;
        fs::write(project.path().join(".gitattributes"), "*.txt text\n")?;
        fs::write(project.path().join("a.txt"), b"line\r\n")?;

        let (tree, head) = git.snapshot(project.path())?;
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
