//! Real Git plumbing through ordinary scheduler turns. All projects and
//! journals, including the pruning and performance fixtures, are disposable.
mod common;

use common::*;
use sa_engine::adapter::{AdapterError, ErrorClass};
use sa_engine::git_checkpoints::ChangeStatus;
use sa_engine::runner::PassThroughRunner;
use sa_engine::{EngineOptions, RestoreError, RestoreScope, TurnCheckpoint};
use serde_json::json;
use std::{fs, path::Path, sync::Arc, time::Duration};

fn points(f: &Fx, ticket: i64) -> Vec<TurnCheckpoint> {
    f.engine.turn_checkpoints(ticket).unwrap()
}

async fn completed(f: &Fx, ticket: i64) {
    f.finish(ticket, "done").await;
    f.until(|| f.engine.active_count() == 0).await;
}

fn selected(paths: &[&str]) -> RestoreScope {
    RestoreScope::Paths(paths.iter().map(|p| p.to_string()).collect())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_ignore_rules_cannot_claim_existing_user_files() {
    let f = Fx::new(
        script(|ctx| async move {
            fs::write(ctx.req.cwd.join(".gitignore"), "").unwrap();
            Ok("done".into())
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    project_file(&f.project, ".gitignore", b"private/\nuser.bin\n");
    project_file(&f.project, "user.bin", b"existing");
    fs::create_dir(f.project.join("private")).unwrap();
    project_file(&f.project, "private/secret", b"also existing");
    let ticket = f.begin(f.params().profile("partial")).await;
    completed(&f, ticket).await;
    let id = points(&f, ticket)[0].id;
    let p = f.engine.checkpoint_preview(id).unwrap();
    assert_eq!(
        p.files.iter().map(|v| v.path.as_str()).collect::<Vec<_>>(),
        [".gitignore"]
    );
    assert_eq!(
        p.external_changes
            .iter()
            .map(|v| v.path.as_str())
            .collect::<Vec<_>>(),
        ["private/secret", "user.bin"]
    );
    for path in ["private/secret", "user.bin"] {
        assert_eq!(
            f.engine
                .checkpoint_restore(id, selected(&[path]), &p.token)
                .unwrap_err()
                .downcast::<RestoreError>()
                .unwrap(),
            RestoreError::UnauthorizedPath
        );
    }
    assert_eq!(fs::read(f.project.join("user.bin")).unwrap(), b"existing");
    assert_eq!(
        fs::read(f.project.join("private/secret")).unwrap(),
        b"also existing"
    );
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn visibility_changes_outside_the_tree_do_not_prove_absence() {
    let f = Fx::new(
        script(|ctx| async move {
            fs::write(ctx.req.cwd.join(".git/info/exclude"), "").unwrap();
            fs::remove_dir(ctx.req.cwd.join("empty")).unwrap();
            fs::write(ctx.req.cwd.join("empty"), "replacement").unwrap();
            fs::write(ctx.req.cwd.join("new"), "authored").unwrap();
            Ok("done".into())
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    let ticket = f.create(f.params().profile("partial")).await;
    fs::write(f.project.join(".git/info/exclude"), "private.bin\n").unwrap();
    project_file(&f.project, "private.bin", b"pre-existing");
    fs::create_dir(f.project.join("empty")).unwrap();
    f.engine.start().unwrap();
    completed(&f, ticket).await;
    let point = points(&f, ticket)[0].id;
    let p = f.engine.checkpoint_preview(point).unwrap();
    assert_eq!(
        p.files.iter().map(|v| v.path.as_str()).collect::<Vec<_>>(),
        ["new"]
    );
    assert_eq!(
        p.external_changes
            .iter()
            .map(|v| v.path.as_str())
            .collect::<Vec<_>>(),
        ["empty", "private.bin"]
    );
    assert_eq!(
        f.engine
            .checkpoint_restore(point, selected(&["private.bin"]), &p.token)
            .unwrap_err()
            .downcast::<RestoreError>()
            .unwrap(),
        RestoreError::UnauthorizedPath
    );
    assert_eq!(
        fs::read(f.project.join("private.bin")).unwrap(),
        b"pre-existing"
    );
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manual_retry_pairs_distinct_attempts_of_the_same_turn() {
    let f = Fx::new(
        script(|ctx| async move {
            let path = ctx.req.cwd.join("result");
            if !path.exists() {
                fs::write(path, "failed attempt").unwrap();
                return Err(AdapterError::new(ErrorClass::Permission, "failed"));
            }
            fs::write(path, "retried").unwrap();
            Ok("done".into())
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    let ticket = f.begin(f.params().profile("partial")).await;
    f.finish(ticket, "failed").await;
    f.until(|| f.engine.active_count() == 0).await;
    let job = points(&f, ticket)[0].job;
    f.engine.retry(job).unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[0].turn, rows[3].turn);
    for [start, end] in rows.as_chunks::<2>().0 {
        assert!(start.attempt.is_some());
        assert_eq!(start.attempt, end.attempt);
        assert_eq!((start.phase.as_str(), end.phase.as_str()), ("start", "end"));
    }
    assert_ne!(rows[0].attempt, rows[2].attempt);
    for row in &rows {
        assert_eq!(row.state, "captured");
        assert_eq!(
            text(git(
                &f.project,
                &["rev-parse", row.reference.as_deref().unwrap()]
            )),
            *row.commit_id.as_ref().unwrap()
        );
    }
    let p = f.engine.checkpoint_preview(rows[1].id).unwrap();
    assert_eq!(p.files.len(), 1);
    #[cfg(windows)]
    {
        f.engine
            .checkpoint_restore(rows[1].id, selected(&["result"]), &p.token)
            .unwrap();
        assert_eq!(
            fs::read(f.project.join("result")).unwrap(),
            b"failed attempt"
        );
    }
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_full_profile_reader_cannot_donate_an_authored_path() {
    let peer_running = Gate::new();
    let owner_running = Gate::new();
    let release_peer = Gate::new();
    let release_owner = Gate::new();
    let gates = (
        peer_running.clone(),
        owner_running.clone(),
        release_peer.clone(),
        release_owner.clone(),
    );
    let f = Fx::new(
        script(move |ctx| {
            let (pr, ow, rp, ro) = gates.clone();
            async move {
                if ctx.depth() > 0 {
                    assert_eq!(ctx.packet["this_turn_can_write"], true);
                    pr.open();
                    rp.wait().await;
                    fs::write(ctx.req.cwd.join("foreign"), "peer bytes").unwrap();
                } else if ctx.req.ticket == 1 && ctx.turn() == 1 {
                    return Ok(send(json!({"body":"peer","write":false})));
                } else if ctx.req.ticket != 1 {
                    ow.open();
                    ro.wait().await;
                    fs::write(ctx.req.cwd.join("own"), "owner bytes").unwrap();
                }
                Ok("done".into())
            }
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    let other = f.begin(f.params().profile("full")).await;
    assert_eq!(other, 1);
    f.until(|| peer_running.is_open()).await;
    let owner = f.create(f.params().profile("full")).await;
    f.until(|| owner_running.is_open()).await;
    release_peer.open();
    // Both turns are already admitted. Keep subsequent admissions out of
    // the measured overlap while the peer ends and the owner's own edit runs.
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.int("SELECT count(*) FROM turn_checkpoints c JOIN jobs j ON j.id=c.job WHERE j.parent IS NOT NULL AND j.writing=0 AND c.phase='end' AND c.state='captured'") != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        release_owner.open();
        while !points(&f,owner).iter().any(|r|r.phase=="end") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    completed(&f, owner).await;
    f.finish(other, "done").await;
    let id = points(&f, owner)[0].id;
    let p = f.engine.checkpoint_preview(id).unwrap();
    assert!(
        p.external_changes.iter().any(|v| v.path == "foreign"),
        "{p:?}"
    );
    assert!(p.files.iter().any(|v| v.path == "own"), "{p:?}");
    assert_eq!(
        f.engine
            .checkpoint_restore(id, selected(&["foreign"]), &p.token)
            .unwrap_err()
            .downcast::<RestoreError>()
            .unwrap(),
        RestoreError::UnauthorizedPath
    );
    assert_eq!(fs::read(f.project.join("foreign")).unwrap(), b"peer bytes");
    // If the overlapping peer could not publish an end snapshot, none of the
    // changes in this window can be separated from its writes.
    f.engine
        .db()
        .tx(|q| {
            q.run(
                "UPDATE turn_checkpoints SET state='skipped' WHERE job IN
        (SELECT id FROM jobs WHERE ticket=? AND parent IS NOT NULL) AND phase='end'",
                &[&other],
            )
        })
        .unwrap();
    let unknown = f.engine.checkpoint_preview(id).unwrap();
    assert!(unknown.files.is_empty());
    assert_eq!(unknown.external_changes.len(), 2);
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandboxed_reader_does_not_taint_an_overlapping_writer() {
    let entered = Gate::new();
    let release = Gate::new();
    let gates = (entered.clone(), release.clone());
    let f = Fx::new(
        script(move |ctx| {
            let (entered, release) = gates.clone();
            async move {
                if ctx.req.writable {
                    fs::write(ctx.req.cwd.join("authored"), "owned").unwrap();
                } else {
                    entered.open();
                    release.wait().await;
                }
                Ok("done".into())
            }
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    let reader = f.begin(f.params().profile("readonly")).await;
    f.until(|| entered.is_open()).await;
    let writer = f.create(f.params().profile("partial")).await;
    f.finish(writer, "done").await;
    release.open();
    completed(&f, reader).await;
    let id = points(&f, writer)[0].id;
    let preview = f.engine.checkpoint_preview(id).unwrap();
    assert_eq!(
        preview
            .files
            .iter()
            .map(|p| p.path.as_str())
            .collect::<Vec<_>>(),
        ["authored"]
    );
    assert!(preview.external_changes.is_empty());
    assert_eq!(f.int("SELECT count(*) FROM checkpoint_overlaps"), 0);
    f.engine.close().await;
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap().trim_end().into()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writing_turn_captures_disk_bytes_and_preserves_staged_index_branch_and_head() {
    let f = Fx::new(
        script(|c| async move {
            fs::write(c.req.cwd.join("a.txt"), b"written\r\n").unwrap();
            fs::write(c.req.cwd.join("ignored.tmp"), "ignored").unwrap();
            Ok("done".into())
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    project_file(&f.project, ".gitattributes", b"*.txt text\n");
    project_file(&f.project, ".gitignore", b"*.tmp\n");
    project_file(&f.project, "a.txt", b"original\r\n");
    let ticket = f.create(f.params().profile("partial")).await;
    project_file(&f.project, "a.txt", b"staged\n");
    git(&f.project, &["add", "a.txt"]);
    project_file(&f.project, "a.txt", b"unstaged\r\n");
    project_file(&f.project, "forced.tmp", b"staged");
    git(&f.project, &["add", "-f", "forced.tmp"]);
    project_file(&f.project, "forced.tmp", b"working bytes");
    let index = fs::read(f.project.join(".git/index")).unwrap();
    let head_file = fs::read(f.project.join(".git/HEAD")).unwrap();
    let head = text(git(&f.project, &["rev-parse", "HEAD"]));
    let branches = git(&f.project, &["for-each-ref", "refs/heads"]);
    f.engine.start().unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    assert_eq!(rows.len(), 2, "{rows:?}");
    for ((r, phase), content) in rows
        .iter()
        .zip(["start", "end"])
        .zip([b"unstaged\r\n".as_slice(), b"written\r\n"])
    {
        assert_eq!(
            (&*r.phase, &*r.state, r.main_tree),
            (phase, "captured", true),
            "{r:?}"
        );
        let reference = r.reference.as_deref().unwrap();
        assert_eq!(
            r.commit_id.as_deref().unwrap(),
            text(git(&f.project, &["rev-parse", reference]))
        );
        assert_eq!(
            git(
                &f.project,
                &["cat-file", "blob", &format!("{reference}:a.txt")]
            ),
            content
        );
        assert!(git(&f.project, &["ls-tree", reference, "ignored.tmp"]).is_empty());
        assert_eq!(
            git(
                &f.project,
                &["cat-file", "blob", &format!("{reference}:forced.tmp")]
            ),
            b"working bytes"
        );
    }
    assert_eq!(
        text(git(
            &f.project,
            &[
                "rev-parse",
                &format!("{}^", rows[0].reference.as_ref().unwrap())
            ]
        )),
        head
    );
    assert_eq!(
        text(git(
            &f.project,
            &[
                "rev-parse",
                &format!("{}^", rows[1].reference.as_ref().unwrap())
            ]
        )),
        head
    );
    assert_eq!(fs::read(f.project.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read(f.project.join(".git/HEAD")).unwrap(), head_file);
    assert_eq!(git(&f.project, &["for-each-ref", "refs/heads"]), branches);
    assert_eq!(
        f.int("SELECT count(*) FROM events WHERE kind='checkpoint.captured'"),
        2
    );
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_turn_has_no_checkpoint_and_expired_capture_does_not_fail_a_writer() {
    for (profile, expected_rows) in [("readonly", 0), ("partial", 2)] {
        let f = Fx::with(
            script(|_| async { Ok("done".into()) }),
            t1_catalog(),
            EngineOptions {
                checkpoint_timeout: Duration::from_millis(1),
                ..quiet()
            },
        );
        f.reserve_git_fixture().await;
        let ticket = f.begin(f.params().profile(profile)).await;
        completed(&f, ticket).await;
        f.until(|| points(&f, ticket).len() == expected_rows).await;
        for r in points(&f, ticket) {
            assert_eq!(r.state, "skipped", "{r:?}");
            assert!(r.reason.unwrap().contains("超时"));
        }
        assert_eq!(
            f.int("SELECT count(*) FROM events WHERE kind='checkpoint.skipped'"),
            expected_rows as i64
        );
        assert!(git(&f.project, &["for-each-ref", "refs/sa/checkpoints"]).is_empty());
        f.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preview_follows_turn_boundaries_and_safe_restore_binds_to_preview() {
    let f = Fx::new(
        script(|c| async move {
            if c.turn() == 1 {
                fs::write(c.req.cwd.join("edited"), "first").unwrap();
                fs::write(c.req.cwd.join("mixed"), "turn edit").unwrap();
                fs::remove_file(c.req.cwd.join("removed")).unwrap();
            } else {
                fs::write(c.req.cwd.join("new"), "added").unwrap();
            }
            Ok("done".into())
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    project_file(&f.project, "edited", b"before");
    project_file(&f.project, "removed", b"bring back");
    let ticket = f.begin(f.params().profile("partial")).await;
    completed(&f, ticket).await;
    project_file(&f.project, "user-commit", b"outside turn");
    git(&f.project, &["add", "user-commit"]);
    git(&f.project, &["commit", "-qm", "user change"]);
    project_file(&f.project, "user-edit", b"untracked between turns");
    project_file(
        &f.project,
        "mixed",
        b"user edit on a previously authored path",
    );
    f.engine.follow(ticket, "second", false).unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    let id = rows[0].id;
    assert_eq!(
        f.engine
            .checkpoint_restore(id, selected(&["edited"]), "")
            .unwrap_err()
            .downcast::<RestoreError>()
            .unwrap(),
        RestoreError::PreviewRequired
    );
    let stale = f.engine.checkpoint_preview(id).unwrap();
    let preview = f.engine.checkpoint_preview(id).unwrap();
    assert_ne!(stale.token, preview.token);
    assert_eq!(
        f.engine
            .checkpoint_restore(id, selected(&["edited"]), &stale.token)
            .unwrap_err()
            .downcast::<RestoreError>()
            .unwrap(),
        RestoreError::PreviewRequired
    );
    let names = preview
        .files
        .iter()
        .map(|c| c.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["edited", "new", "removed"]);
    assert_eq!(preview.files[0].status, ChangeStatus::Modified);
    assert_eq!(
        (
            preview.files[0].checkpoint_size,
            preview.files[0].current_size
        ),
        (Some(6), Some(5))
    );
    assert_eq!(preview.files[1].status, ChangeStatus::Added);
    assert_eq!(preview.files[2].status, ChangeStatus::Deleted);
    assert_eq!(
        preview
            .external_changes
            .iter()
            .map(|c| c.path.as_str())
            .collect::<Vec<_>>(),
        ["mixed", "user-commit", "user-edit"]
    );
    // The end of turn 1 starts after that turn's own interval.
    assert_eq!(
        f.engine.checkpoint_preview(rows[1].id).unwrap().files.len(),
        1
    );
    let error = |scope| {
        f.engine
            .checkpoint_restore(id, scope, &preview.token)
            .unwrap_err()
            .downcast::<RestoreError>()
            .unwrap()
    };
    assert_eq!(
        error(RestoreScope::AuthoredPaths),
        RestoreError::MainTreeWholeTree
    );
    assert_eq!(
        error(selected(&["user-edit"])),
        RestoreError::UnauthorizedPath
    );
    project_file(&f.project, "new", b"other writer");
    assert_eq!(error(selected(&["edited", "new"])), RestoreError::Changed);
    assert_eq!(fs::read(f.project.join("edited")).unwrap(), b"first");
    #[cfg(windows)]
    {
        project_file(&f.project, "new", b"added");
        let receipt = f
            .engine
            .checkpoint_restore(id, selected(&["edited", "new", "removed"]), &preview.token)
            .unwrap();
        assert_eq!(receipt.records.len(), 3);
        for r in &receipt.records {
            for p in ["before.bin", "target.bin", "intent.json", "result.json"] {
                assert!(r.join(p).is_file());
            }
            let result: serde_json::Value =
                serde_json::from_slice(&fs::read(r.join("result.json")).unwrap()).unwrap();
            assert_eq!(result["state"], "committed");
        }
        assert_eq!(fs::read(f.project.join("edited")).unwrap(), b"before");
        assert!(!f.project.join("new").exists());
        assert_eq!(fs::read(f.project.join("removed")).unwrap(), b"bring back");
        assert_eq!(
            fs::read(f.project.join("user-edit")).unwrap(),
            b"untracked between turns"
        );
        assert_eq!(
            f.int("SELECT count(*) FROM events WHERE kind='checkpoint.restored'"),
            1
        );
    }
    f.engine.close().await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn isolated_worktree_restores_only_authored_paths() {
    let f = Fx::new(
        script(|c| async move {
            if c.depth() == 0 && c.turn() == 1 {
                return Ok(send(
                    json!({"id":"writer","write":true,"body":"write in isolation"}),
                ));
            }
            if c.depth() > 0 {
                fs::write(c.req.cwd.join("added"), "isolated").unwrap();
                fs::write(c.req.cwd.join("tracked"), "modified").unwrap();
            }
            Ok("done".into())
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    project_file(&f.project, "tracked", b"initial");
    let ticket = f.create(f.params().profile("full")).await;
    f.engine.set_isolated_writers(ticket, true).unwrap();
    f.engine.start().unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    let r = rows
        .iter()
        .find(|r| !r.main_tree && r.phase == "start")
        .unwrap();
    let cwd = Path::new(&r.cwd);
    fs::write(cwd.join("external"), "keep").unwrap();
    let preview = f.engine.checkpoint_preview(r.id).unwrap();
    assert_eq!(preview.files.len(), 2);
    let receipt = f
        .engine
        .checkpoint_restore(r.id, RestoreScope::AuthoredPaths, &preview.token)
        .unwrap();
    assert_eq!(receipt.paths, ["added", "tracked"]);
    assert_eq!(fs::read(cwd.join("tracked")).unwrap(), b"initial");
    assert!(!cwd.join("added").exists());
    assert_eq!(fs::read(cwd.join("external")).unwrap(), b"keep");
    assert_eq!(fs::read(f.project.join("tracked")).unwrap(), b"initial");
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failure_cancel_and_wall_deadline_capture_final_bytes_and_hold_writer_exclusion() {
    for mode in ["failure", "cancel", "timeout"] {
        let entered = Gate::new();
        let signal = entered.clone();
        let f = Fx::with(
            script(move |c| {
                let signal = signal.clone();
                async move {
                    fs::write(c.req.cwd.join("partial"), mode).unwrap();
                    signal.open();
                    if mode == "failure" {
                        return Err(AdapterError::new(ErrorClass::Permission, "refused"));
                    }
                    c.cancel.cancelled().await;
                    Err(AdapterError::new(ErrorClass::Cancelled, "cancelled"))
                }
            }),
            t1_catalog(),
            EngineOptions {
                runner: Arc::new(PassThroughRunner {
                    wall_clock: Some(Duration::from_secs(if mode == "timeout" { 1 } else { 60 })),
                }),
                ..quiet()
            },
        );
        f.reserve_git_fixture().await;
        let ticket = f.begin(f.params().profile("partial")).await;
        f.until(|| entered.is_open()).await;
        if mode == "cancel" {
            let id = points(&f, ticket)[0].id;
            assert_eq!(
                f.engine
                    .checkpoint_restore(
                        id,
                        selected(&["partial"]),
                        &f.engine.checkpoint_preview(id).unwrap().token
                    )
                    .unwrap_err()
                    .downcast::<RestoreError>()
                    .unwrap(),
                RestoreError::WriterRunning
            );
            f.engine.cancel(ticket).unwrap();
        }
        f.until(|| points(&f, ticket).iter().any(|p| p.phase == "end"))
            .await;
        let rows = points(&f, ticket);
        let end = rows.iter().find(|p| p.phase == "end").unwrap();
        assert_eq!(
            git(
                &f.project,
                &[
                    "cat-file",
                    "blob",
                    &format!("{}:partial", end.commit_id.as_ref().unwrap())
                ]
            ),
            mode.as_bytes()
        );
        f.engine.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reaching_the_retention_limit_deletes_only_the_oldest_refs() {
    let f = Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog());
    f.reserve_git_fixture().await;
    let ticket = f.create(f.params().profile("partial")).await;
    let job = f.engine.root(ticket).unwrap()["id"].as_i64().unwrap();
    let head = text(git(&f.project, &["rev-parse", "HEAD"]));
    let tree = text(git(&f.project, &["rev-parse", "HEAD^{tree}"]));
    // Two actual consecutive attempts expose any cross-turn parent chain.
    f.engine.start().unwrap();
    completed(&f, ticket).await;
    f.engine.follow(ticket, "second", false).unwrap();
    completed(&f, ticket).await;
    let original = points(&f, ticket);
    assert_eq!(original.len(), 4);
    let gone = tempfile::tempdir().unwrap();
    let source = gone.path().join("source");
    let worktree = gone.path().join("isolated");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q"]);
    git(&source, &["commit", "--allow-empty", "-qm", "lost"]);
    git(
        &source,
        &[
            "worktree",
            "add",
            "--detach",
            worktree.to_str().unwrap(),
            "HEAD",
        ],
    );
    let lost_commit = text(git(&worktree, &["rev-parse", "HEAD"]));
    let lost_ref = format!("refs/sa/checkpoints/t{ticket}/j{job}/499-end");
    git(&worktree, &["update-ref", &lost_ref, &lost_commit]);
    f.engine.db().tx(|q| q.run("INSERT INTO turn_checkpoints(id,ticket,job,turn,phase,cwd,main_tree,ref,commit_id,tree,state,elapsed_ms,created,common_dir)
        VALUES(0,?,?,499,'end',?,0,?,?,?,'captured',0,0,?)", &[&ticket,&job,&worktree.to_string_lossy().as_ref(),&lost_ref,&lost_commit,&tree,&source.join(".git").to_string_lossy().as_ref()])).unwrap();
    gone.close().unwrap();
    seed_legacy_refs(&f, ticket, 197);
    f.engine.follow(ticket, "third", false).unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    assert_eq!(rows.len(), 204);
    assert!(rows[0].reason.is_some(), "{:?}", rows[0]);
    assert_eq!(rows[0].state, "pending_prune");
    assert!(rows[1..4].iter().all(|p| p.state == "pruned"));
    assert!(rows[4..].iter().all(|p| p.state == "captured"));
    let reachable = text(git(&f.project, &["rev-list", "--all"]));
    for old in &original[..3] {
        assert!(
            !reachable
                .lines()
                .any(|oid| Some(oid) == old.commit_id.as_deref()),
            "{old:?}"
        );
    }
    let refs = text(git(
        &f.project,
        &["for-each-ref", "--format=%(refname)", "refs/sa/checkpoints"],
    ));
    assert_eq!(refs.lines().count(), 200);
    for old in &rows[..4] {
        assert!(!refs.lines().any(|r| Some(r) == old.reference.as_deref()));
    }
    assert_eq!(text(git(&f.project, &["rev-parse", "HEAD"])), head);
    f.engine.close().await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_restore_refuses_a_hardlink_and_a_junction_after_preview() {
    use std::process::Command;
    let f = Fx::new(
        script(|c| async move {
            fs::write(c.req.cwd.join("nested/file"), b"writer").unwrap();
            Ok("done".into())
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    fs::create_dir(f.project.join("nested")).unwrap();
    project_file(&f.project, "nested/file", b"checkpoint");
    let ticket = f.begin(f.params().profile("partial")).await;
    completed(&f, ticket).await;
    let id = points(&f, ticket)[0].id;
    let preview = f.engine.checkpoint_preview(id).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let alias = outside.path().join("alias");
    fs::hard_link(f.project.join("nested/file"), &alias).unwrap();
    let restore = || {
        f.engine
            .checkpoint_restore(id, selected(&["nested/file"]), &preview.token)
            .unwrap_err()
    };
    assert!(format!("{:#}", restore()).contains("硬链接"));
    assert_eq!(fs::read(alias).unwrap(), b"writer");
    let dir = f.project.join("nested");
    fs::rename(&dir, f.project.join("original")).unwrap();
    fs::write(outside.path().join("file"), b"writer").unwrap();
    assert!(
        Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&dir)
            .arg(outside.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(format!("{:#}", restore()).contains("重解析点"));
    assert_eq!(fs::read(outside.path().join("file")).unwrap(), b"writer");
    fs::remove_dir(dir).unwrap();
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "performance fixture writes 10,000 tracked files and 128 MiB of ignored data"]
async fn capture_budget_on_ten_thousand_files() {
    let f = Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog());
    f.reserve_git_fixture().await;
    git(&f.project, &["init", "-q"]);
    project_file(&f.project, ".gitignore", b"target/\n");
    fs::create_dir(f.project.join("target")).unwrap();
    let block = vec![0; 1024 * 1024];
    for i in 0..128 {
        project_file(&f.project, &format!("target/{i:03}.bin"), &block);
    }
    for i in 0..9999 {
        project_file(
            &f.project,
            &format!("f{i}.txt"),
            format!("line {i}\r\n").as_bytes(),
        );
    }
    git(&f.project, &["-c", "core.autocrlf=false", "add", "."]);
    git(&f.project, &["commit", "-qm", "base"]);
    let ticket = f.begin(f.params().profile("partial")).await;
    completed(&f, ticket).await;
    f.until(|| points(&f, ticket).len() == 2).await;
    for c in points(&f, ticket) {
        println!("{} {} {} ms {:?}", c.phase, c.state, c.elapsed_ms, c.reason);
        assert!(matches!(c.state.as_str(), "captured" | "skipped"));
        if c.state == "captured" {
            assert!(c.elapsed_ms <= 5000);
        } else {
            assert!(c.reason.unwrap().contains("超时"));
        }
    }
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_settles_interrupted_publications_against_the_actual_refs() {
    let mut f = Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog());
    f.reserve_git_fixture().await;
    let ticket = f.begin(f.params().profile("partial")).await;
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    git(
        &f.project,
        &["update-ref", "-d", rows[1].reference.as_deref().unwrap()],
    );
    f.engine.db().tx(|q| {
        q.run("UPDATE turn_checkpoints SET state='failed', reason='检查点引用发布待确认' WHERE ticket=?", &[&ticket])?;
        Ok(())
    }).unwrap();
    f.restart(quiet()).await;
    let recovered = points(&f, ticket);
    assert_eq!(recovered[0].state, "captured");
    assert_eq!(recovered[1].state, "failed");
    assert_eq!(
        git(
            &f.project,
            &["for-each-ref", "--format=%(refname)", "refs/sa/checkpoints"]
        )
        .split(|b| *b == b'\n')
        .filter(|s| !s.is_empty())
        .count(),
        1
    );
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nested_project_paths_are_relative_to_the_turn_directory() {
    let f = Fx::new(
        script(|c| async move {
            fs::write(c.req.cwd.join("a"), b"after").unwrap();
            Ok("done".into())
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    git(&f.project, &["init", "-q"]);
    fs::create_dir(f.project.join("sub")).unwrap();
    project_file(&f.project, "sub/a", b"before");
    project_file(&f.project, "sibling", b"outside");
    git(&f.project, &["add", "."]);
    git(&f.project, &["commit", "-qm", "base"]);
    project_file(&f.project, "sibling", b"user edit");
    let mut params = f.params().profile("partial");
    params.cwd = f.project.join("sub");
    let ticket = f.begin(params).await;
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    assert_eq!(rows.len(), 2, "{rows:?}");
    for (row, phase) in rows.iter().zip(["start", "end"]) {
        assert_eq!(
            (row.phase.as_str(), row.state.as_str()),
            (phase, "captured"),
            "{row:?}"
        );
    }
    let start = &rows[0];
    let preview = f.engine.checkpoint_preview(start.id).unwrap();
    assert_eq!(
        preview
            .files
            .iter()
            .map(|p| p.path.as_str())
            .collect::<Vec<_>>(),
        ["a"]
    );
    assert!(preview.external_changes.is_empty());
    #[cfg(windows)]
    {
        f.engine
            .checkpoint_restore(start.id, selected(&["a"]), &preview.token)
            .unwrap();
        assert_eq!(fs::read(f.project.join("sub/a")).unwrap(), b"before");
    }
    assert_eq!(fs::read(f.project.join("sibling")).unwrap(), b"user edit");
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn five_second_deadline_kills_git_waiting_for_a_real_ref_lock() {
    let f = Fx::new(
        script(|_| async { Ok("done despite capture timeout".into()) }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    git(&f.project, &["init", "--ref-format=files", "-q"]);
    let ticket = f.create(f.params().profile("partial")).await;
    let job = f.engine.root(ticket).unwrap()["id"].as_i64().unwrap();
    git(&f.project, &["config", "core.filesRefLockTimeout", "30000"]);
    let journal = fs::canonicalize(&f.data).unwrap();
    let journal = journal.to_str().unwrap();
    let digest = format!("{:x}", Sha256::digest(journal.as_bytes()));
    let dir = f.project.join(format!(
        ".git/refs/sa/checkpoints/{}/t{ticket}/j{job}",
        &digest[..32]
    ));
    fs::create_dir_all(&dir).unwrap();
    // Hold project preparation until admission has allocated the execution ID.
    use sha2::{Digest, Sha256};
    let mut path = fs::canonicalize(&f.project)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) {
        path = path.to_lowercase();
    }
    let lock = fs::File::open(
        std::env::temp_dir()
            .join("super-agent-project-git-locks")
            .join(format!("{:x}.lock", Sha256::digest(path.as_bytes()))),
    )
    .unwrap();
    lock.lock().unwrap();
    f.engine.start().unwrap();
    f.until(|| f.int("SELECT count(*) FROM events WHERE kind='turn.admitted'") == 1)
        .await;
    let attempt = f.int("SELECT seq FROM events WHERE kind='turn.admitted'");
    let reference = format!("1-a{attempt}-start");
    let ref_lock = dir.join(format!("{reference}.lock"));
    fs::write(&ref_lock, "owned by fixture").unwrap();
    drop(lock);
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    let start = rows.iter().find(|r| r.phase == "start").unwrap();
    assert_eq!(start.state, "skipped", "{start:?}");
    assert!(start.reason.as_deref().unwrap().contains("超时"));
    assert!((4900..10_000).contains(&start.elapsed_ms), "{start:?}");
    assert!(!dir.join(reference).exists());
    assert_eq!(
        rows.iter().find(|r| r.phase == "end").unwrap().state,
        "captured"
    );
    assert_eq!(fs::read(ref_lock).unwrap(), b"owned by fixture");
    f.engine.close().await;
}

fn assert_blob_never_written(repo: &Path, sentinel: &Path) {
    let oid = text(git(
        repo,
        &["hash-object", "--no-filters", sentinel.to_str().unwrap()],
    ));
    let reachable = text(git(
        repo,
        &["rev-list", "--objects", "--glob=refs/sa/checkpoints/*"],
    ));
    assert!(!reachable.is_empty());
    assert!(
        !reachable
            .lines()
            .any(|line| line.split_whitespace().next() == Some(&oid))
    );
    let exists = std::process::Command::new("git")
        .current_dir(repo)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["cat-file", "-e", &oid])
        .status()
        .unwrap();
    assert!(
        !exists.success(),
        "unreachable sentinel blob was written: {oid}"
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn capture_excludes_junction_and_never_stores_its_target() {
    let f = Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog());
    f.reserve_git_fixture().await;
    let ticket = f.create(f.params().profile("partial")).await;
    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("sentinel");
    fs::write(
        &sentinel,
        b"outside junction sentinel for checkpoint capture",
    )
    .unwrap();
    let junction = f.project.join("alias[1]");
    // Even entries seeded in the private index from HEAD must disappear.
    fs::create_dir(&junction).unwrap();
    fs::write(junction.join("old"), "old tracked content").unwrap();
    git(&f.project, &["add", "--", "alias[1]/old"]);
    git(&f.project, &["commit", "-qm", "prior ordinary directory"]);
    fs::remove_file(junction.join("old")).unwrap();
    fs::remove_dir(&junction).unwrap();
    assert!(
        std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junction)
            .arg(outside.path())
            .status()
            .unwrap()
            .success()
    );
    f.engine.start().unwrap();
    completed(&f, ticket).await;
    fs::remove_dir(junction).unwrap();
    let rows = points(&f, ticket);
    assert_eq!(rows.len(), 2);
    for r in &rows {
        assert_eq!(r.state, "captured", "{r:?}");
        assert!(
            git(
                &f.project,
                &[
                    "--literal-pathspecs",
                    "ls-tree",
                    r.tree.as_deref().unwrap(),
                    "--",
                    "alias[1]"
                ]
            )
            .is_empty()
        );
    }
    // Still reported after the junction disappears from the live directory.
    let preview = f.engine.checkpoint_preview(rows[0].id).unwrap();
    assert!(preview.excluded_paths.contains("alias[1]"));
    assert_blob_never_written(&f.project, &sentinel);
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flattened_gitlink_does_not_make_existing_files_deletable() {
    let f = Fx::new(
        script(|ctx| async move {
            let root = &ctx.req.cwd;
            fs::rename(
                root.join("nested/.git"),
                root.parent().unwrap().join("inner-admin"),
            )
            .unwrap();
            fs::write(root.join("ordinary"), "authored").unwrap();
            Ok("done".into())
        }),
        t1_catalog(),
    );
    f.reserve_git_fixture().await;
    let ticket = f.create(f.params().profile("partial")).await;
    let nested = f.project.join("nested");
    fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "-q"]);
    fs::write(nested.join("keep"), "existing local file").unwrap();
    git(&nested, &["add", "."]);
    git(&nested, &["commit", "-qm", "inner"]);
    git(&f.project, &["add", "nested"]);
    git(&f.project, &["commit", "-qm", "outer gitlink"]);
    f.engine.start().unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    assert_eq!(rows.len(), 2);
    assert!(
        text(git(
            &f.project,
            &["ls-tree", rows[0].tree.as_deref().unwrap(), "nested"]
        ))
        .starts_with("160000 ")
    );
    assert_eq!(
        git(
            &f.project,
            &[
                "cat-file",
                "blob",
                &format!("{}:nested/keep", rows[1].tree.as_deref().unwrap())
            ]
        ),
        b"existing local file"
    );
    // Exercise the gitlink in the tree independently of the scanner’s exclusion list.
    f.engine.db().tx(|q| q.run("UPDATE turn_checkpoints SET ignored=json_set(ignored,'$.excluded',json('[]')) WHERE ticket=?", &[&ticket])).unwrap();
    let p = f.engine.checkpoint_preview(rows[0].id).unwrap();
    assert_eq!(
        p.files.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
        ["ordinary"]
    );
    assert!(p.external_changes.iter().any(|c| c.path == "nested/keep"));
    assert_eq!(
        f.engine
            .checkpoint_restore(rows[0].id, selected(&["nested/keep"]), &p.token)
            .unwrap_err()
            .downcast::<RestoreError>()
            .unwrap(),
        RestoreError::UnauthorizedPath
    );
    assert_eq!(
        fs::read(nested.join("keep")).unwrap(),
        b"existing local file"
    );
    // A genuine old capture cannot prove which regular blobs came through
    // reparse points. Its differences remain readable but cannot be applied.
    f.engine.db().tx(|q| q.run("UPDATE turn_checkpoints SET ignored=json_remove(ignored,'$.excluded') WHERE ticket=?", &[&ticket])).unwrap();
    let old = f.engine.checkpoint_preview(rows[0].id).unwrap();
    assert!(old.files.is_empty());
    assert!(old.external_changes.iter().any(|c| c.path == "ordinary"));
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_project_journal_is_absent_from_every_checkpoint_tree() {
    let f = Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog());
    f.reserve_git_fixture().await;
    let repo = f.dir.path();
    git(repo, &["init", "-q"]);
    let sentinel = f.data.join("private.txt");
    fs::write(&sentinel, "previously tracked public value").unwrap();
    git(repo, &["add", "state/private.txt"]);
    git(repo, &["commit", "-qm", "base"]);
    fs::write(&sentinel, "journal secret that must never enter git").unwrap();
    assert!(f.data.join("hub.sqlite3").is_file());
    let mut params = f.params().profile("partial");
    params.cwd = repo.to_owned();
    let ticket = f.begin(params).await;
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    assert_eq!(rows.len(), 2);
    for r in rows {
        assert_eq!(r.state, "captured", "{r:?}");
        assert!(
            git(
                repo,
                &["ls-tree", r.tree.as_deref().unwrap(), "--", "state"]
            )
            .is_empty()
        );
        let p = f.engine.checkpoint_preview(r.id).unwrap();
        assert!(p.excluded_paths.contains("state"));
    }
    assert_blob_never_written(repo, &sentinel);
    f.engine.close().await;
}

// Populate real old-format refs without running hundreds of adapter turns.
fn seed_legacy_refs(f: &Fx, ticket: i64, count: i64) -> Vec<String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let job = f.engine.root(ticket).unwrap()["id"].as_i64().unwrap();
    let head = text(git(&f.project, &["rev-parse", "HEAD"]));
    let tree = text(git(&f.project, &["rev-parse", "HEAD^{tree}"]));
    let mut child = Command::new("git")
        .current_dir(&f.project)
        .args(["update-ref", "--stdin"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let refs = f.engine.db().tx(|q| {
        let mut refs = Vec::new();
        for turn in 1000..1000 + count {
            let name = format!("refs/sa/checkpoints/t{ticket}/j{job}/{turn}-end");
            writeln!(input, "create {name} {head}")?;
            q.run("INSERT INTO turn_checkpoints(ticket,job,turn,phase,cwd,main_tree,ref,commit_id,tree,state,elapsed_ms,created)
                VALUES(?,?,?,'end',?,1,?,?,?,'captured',0,0)", &[&ticket,&job,&turn,&f.project.to_string_lossy().as_ref(),&name,&head,&tree])?;
            refs.push(name);
        }
        Ok(refs)
    }).unwrap();
    drop(input);
    assert!(child.wait().unwrap().success());
    refs
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_prune_retries_on_capture_and_on_restart_below_quota() {
    let mut f = Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog());
    f.reserve_git_fixture().await;
    git(&f.project, &["init", "-q", "--ref-format=files"]);
    git(&f.project, &["config", "core.filesRefLockTimeout", "0"]);
    let ticket = f.create(f.params().profile("partial")).await;
    let refs = seed_legacy_refs(&f, ticket, 200);
    let lock = |i: usize| f.project.join(".git").join(format!("{}.lock", refs[i]));
    let (lock0, lock1) = (lock(0), lock(1));
    fs::write(&lock0, "held").unwrap();
    fs::write(&lock1, "held").unwrap();
    f.engine.start().unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    for (i, row) in rows[..2].iter().enumerate() {
        assert_eq!(row.state, "pending_prune", "{row:?}");
        assert!(row.reason.is_some());
        assert_eq!(
            text(git(&f.project, &["rev-parse", "--verify", &refs[i]])),
            row.commit_id.as_deref().unwrap()
        );
    }
    fs::remove_file(lock0).unwrap();
    f.engine
        .follow(ticket, "retry on next capture", false)
        .unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    assert_eq!(rows[0].state, "pruned");
    assert_eq!(rows[1].state, "pending_prune");
    assert!(git(&f.project, &["for-each-ref", &refs[0]]).is_empty());
    assert_eq!(rows.iter().filter(|r| r.state == "captured").count(), 200);
    fs::remove_file(lock1).unwrap();
    f.restart(quiet()).await;
    assert_eq!(points(&f, ticket)[1].state, "pruned");
    assert!(git(&f.project, &["for-each-ref", &refs[1]]).is_empty());
    f.engine.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn separate_journals_own_distinct_refs_and_still_prune_legacy_names() {
    let a = Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog());
    let mut b = Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog());
    a.reserve_git_fixture().await;
    git(&a.project, &["init", "-q"]);
    git(&a.project, &["commit", "--allow-empty", "-qm", "base"]);
    let first = a.create(a.params().profile("partial")).await;
    let mut params = b.params().profile("partial");
    params.cwd = a.project.clone();
    let second = b.create(params).await;
    assert_eq!(first, second);
    let old = seed_legacy_refs(&a, first, 200);
    let legacy = points(&a, first);
    assert_eq!(legacy[0].reference.as_ref(), Some(&old[0]));
    b.engine.start().unwrap();
    completed(&b, second).await;
    a.engine.start().unwrap();
    completed(&a, first).await;
    let rows = points(&a, first);
    let other = points(&b, second);
    assert_eq!(rows.len(), 202);
    assert_eq!(other.len(), 2);
    for (one, two) in rows[200..].iter().zip(&other) {
        assert_eq!(
            (one.job, one.turn, one.attempt, &one.phase),
            (two.job, two.turn, two.attempt, &two.phase)
        );
        assert_ne!(one.namespace, two.namespace);
        assert_ne!(one.reference, two.reference);
        for row in [one, two] {
            assert_eq!(row.state, "captured", "{row:?}");
            assert_eq!(
                text(git(
                    &a.project,
                    &["rev-parse", "--verify", row.reference.as_deref().unwrap()]
                )),
                row.commit_id.as_deref().unwrap()
            );
        }
    }
    for (r, name) in rows[..2].iter().zip(old) {
        assert_eq!(r.state, "pruned");
        assert!(git(&a.project, &["for-each-ref", &name]).is_empty());
    }
    b.restart(quiet()).await;
    b.engine
        .follow(second, "same journal after restart", false)
        .unwrap();
    b.engine.start().unwrap();
    completed(&b, second).await;
    let reopened = points(&b, second);
    assert_eq!(reopened.len(), 4);
    assert!(
        reopened
            .iter()
            .all(|row| row.state == "captured" && row.namespace == other[0].namespace)
    );
    a.engine.close().await;
    b.engine.close().await;
}
