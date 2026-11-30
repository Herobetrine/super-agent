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
        *rows[0].commit_id.as_ref().unwrap()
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
    let preview = f.engine.checkpoint_preview(id).unwrap();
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
            .checkpoint_restore(id, scope)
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
            .checkpoint_restore(id, selected(&["edited", "new", "removed"]))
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
    assert_eq!(f.engine.checkpoint_preview(r.id).unwrap().files.len(), 2);
    let receipt = f
        .engine
        .checkpoint_restore(r.id, RestoreScope::AuthoredPaths)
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
                    .checkpoint_restore(id, selected(&["partial"]))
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
    use std::io::Write;
    use std::process::{Command, Stdio};
    let f = Fx::new(script(|_| async { Ok("done".into()) }), t1_catalog());
    f.reserve_git_fixture().await;
    let ticket = f.create(f.params().profile("partial")).await;
    let job = f.engine.root(ticket).unwrap()["id"].as_i64().unwrap();
    let head = text(git(&f.project, &["rev-parse", "HEAD"]));
    let tree = text(git(&f.project, &["rev-parse", "HEAD^{tree}"]));
    // Seed actual refs in a single Git transaction so this test need only
    // execute one normal turn to exercise retention on both of its captures.
    let mut child = Command::new("git")
        .current_dir(&f.project)
        .args(["update-ref", "--stdin"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    f.engine.db().tx(|q| {
        for turn in 500_i64..700 {
            let reference=format!("refs/sa/checkpoints/t{ticket}/j{job}/{turn}-end");
            writeln!(input,"create {reference} {head}")?;
            q.run("INSERT INTO turn_checkpoints(ticket,job,turn,phase,cwd,main_tree,ref,commit_id,tree,state,elapsed_ms,created)
                VALUES(?,?,?,'end',?,1,?,?,?,'captured',0,0)",&[&ticket,&job,&turn,&f.project.to_string_lossy().as_ref(),&reference,&head,&tree])?;
        }
        Ok(())
    }).unwrap();
    drop(input);
    assert!(child.wait().unwrap().success());
    f.engine.start().unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    assert_eq!(rows.len(), 202);
    assert!(rows[..2].iter().all(|p| p.state == "pruned"));
    assert!(rows[2..].iter().all(|p| p.state == "captured"));
    let refs = text(git(
        &f.project,
        &["for-each-ref", "--format=%(refname)", "refs/sa/checkpoints"],
    ));
    assert_eq!(refs.lines().count(), 200);
    for old in &rows[..2] {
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
    f.engine.checkpoint_preview(id).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let alias = outside.path().join("alias");
    fs::hard_link(f.project.join("nested/file"), &alias).unwrap();
    let restore = || {
        f.engine
            .checkpoint_restore(id, selected(&["nested/file"]))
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
            .checkpoint_restore(start.id, selected(&["a"]))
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
    let dir = f
        .project
        .join(format!(".git/refs/sa/checkpoints/t{ticket}/j{job}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("1-start.lock"), "owned by fixture").unwrap();
    f.engine.start().unwrap();
    completed(&f, ticket).await;
    let rows = points(&f, ticket);
    let start = rows.iter().find(|r| r.phase == "start").unwrap();
    assert_eq!(start.state, "skipped", "{start:?}");
    assert!(start.reason.as_deref().unwrap().contains("超时"));
    assert!((4900..10_000).contains(&start.elapsed_ms), "{start:?}");
    assert!(!dir.join("1-start").exists());
    assert_eq!(
        rows.iter().find(|r| r.phase == "end").unwrap().state,
        "captured"
    );
    assert_eq!(
        fs::read(dir.join("1-start.lock")).unwrap(),
        b"owned by fixture"
    );
    f.engine.close().await;
}
