//! Adapt desktop review checkpoints to the shared, durable per-file restore.
use super::*;
pub(super) use sa_engine::safe_restore::{Receipt, unfinished};
use sa_engine::safe_restore::Plan as FileRestore;
use sa_engine::safe_restore::{inspect_ancestors, safe_relative};
#[cfg(all(test, windows))]
use {sa_engine::safe_restore::record, std::fs::OpenOptions};

#[derive(Clone, Debug)]
pub(super) struct Plan {
    core: FileRestore,
    pub action: &'static str,
    pub preview: String,
    pub complete: bool,
}

impl std::ops::Deref for Plan {
    type Target = FileRestore;
    fn deref(&self) -> &FileRestore { &self.core }
}

pub(super) fn prepare(root: &Path, point: &Checkpoint, change: &Change) -> Result<Plan> {
    ensure!(
        change.area == Area::Checkpoint,
        "只能恢复检查点比较中的文件"
    );
    safe_relative(&change.path)?;
    inspect_ancestors(&root.join(&change.path))?;
    let (expected, current) = read_file(root, &change.path)?;
    ensure!(
        matches!(expected.kind.as_str(), "file" | "missing"),
        "暂不恢复链接或特殊文件"
    );
    let target = point
        .files
        .get(&change.path)
        .filter(|e| e.kind != "missing")
        .cloned();
    ensure!(
        target.as_ref().is_none_or(|e| e.kind == "file"),
        "暂不恢复链接检查点"
    );
    let before = target.as_ref();
    let after = (expected.kind != "missing").then_some(&expected);
    ensure!(
        digest(format!("{before:?}\0{after:?}").as_bytes()) == change.fingerprint,
        "内容已变化，请刷新后重新预览"
    );
    let bytes = if let Some(target) = &target {
        let object = point.store.join("objects").join(&target.hash);
        inspect_ancestors(&object)?;
        let bytes = read_bounded(&object, FILE_CAP)?;
        ensure!(
            bytes.len() == target.size && digest(&bytes) == target.hash,
            "检查点内容摘要不匹配"
        );
        bytes
    } else {
        vec![]
    };
    let (preview, complete) = bytes_diff(&current, &bytes)?;
    let action = match (&target, expected.kind.as_str()) {
        (None, _) => "删除检查点之后新增的文件",
        (Some(_), "missing") => "重新创建已删除的文件",
        _ => "覆盖为检查点内容",
    };
    Ok(Plan {
        action,
        preview,
        complete,
        core: FileRestore {
            root: root.to_path_buf(),
            store: point.store.clone(),
            path: change.path.clone(),
            expected, target, bytes,
            captured: point.captured.clone(),
        },
    })
}

pub(super) fn apply(plan: Plan) -> Result<Receipt> {
    apply_with(plan, || Ok(()))
}

fn apply_with(plan: Plan, after_write: impl FnOnce() -> Result<()>) -> Result<Receipt> {
    sa_engine::safe_restore::apply_with(plan.core, || json!(chrono::Utc::now().to_rfc3339()), after_write)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) -> Vec<u8> {
        let exe = sa_adapters::sys::Sys::from_process()
            .which("git.exe")
            .unwrap();
        let out = Command::new(exe)
            .current_dir(root)
            .args([
                "-c",
                "user.name=Restore Test",
                "-c",
                "user.email=restore@example.invalid",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn fixture() -> (tempfile::TempDir, tempfile::TempDir, PathBuf, Checkpoint) {
        let repo = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        fs::write(repo.path().join("file.txt"), b"checkpoint\n").unwrap();
        fs::create_dir(repo.path().join("nested")).unwrap();
        fs::write(repo.path().join("nested/deleted.txt"), b"return me\n").unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-qm", "baseline"]);
        let root = repository(repo.path()).unwrap();
        let checkpoint = save_checkpoint(data.path(), &root).unwrap();
        (repo, data, root, checkpoint)
    }

    fn plan(root: &Path, checkpoint: &Checkpoint, path: &str) -> Plan {
        let changes = checkpoint_changes(root, checkpoint).unwrap();
        prepare(
            root,
            checkpoint,
            changes.iter().find(|c| c.path == path).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn restore_overwrite_has_preimage_receipt_and_preserves_index_and_other_edits() {
        let (_repo, _data, root, point) = fixture();
        fs::write(root.join("file.txt"), b"staged\n").unwrap();
        git(&root, &["add", "file.txt"]);
        fs::write(root.join("file.txt"), b"current\n").unwrap();
        fs::write(root.join("other.txt"), b"user edit\n").unwrap();
        let index = fs::read(root.join(".git/index")).unwrap();
        let head = git(&root, &["rev-parse", "HEAD"]);
        let restore = plan(&root, &point, "file.txt");
        assert!(restore.preview.contains("-current") && restore.preview.contains("+checkpoint"));
        let receipt = apply(restore).unwrap();
        assert_eq!(fs::read(root.join("file.txt")).unwrap(), b"checkpoint\n");
        assert_eq!(fs::read(root.join("other.txt")).unwrap(), b"user edit\n");
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            fs::read(receipt.path.join("before.bin")).unwrap(),
            b"current\n"
        );
        let result: Value =
            serde_json::from_slice(&fs::read(receipt.path.join("result.json")).unwrap()).unwrap();
        assert_eq!(result["state"], "committed");
    }

    #[test]
    fn restore_preview_rejects_later_edit_or_later_creation() {
        let (_repo, _data, root, point) = fixture();
        fs::write(root.join("file.txt"), b"previewed\n").unwrap();
        let previewed = plan(&root, &point, "file.txt");
        fs::write(root.join("file.txt"), b"new user edit\n").unwrap();
        assert!(
            apply(previewed)
                .unwrap_err()
                .to_string()
                .contains("内容已变化")
        );
        assert_eq!(fs::read(root.join("file.txt")).unwrap(), b"new user edit\n");
        fs::remove_file(root.join("file.txt")).unwrap();
        let deleted = plan(&root, &point, "file.txt");
        fs::write(root.join("file.txt"), b"recreated\n").unwrap();
        assert!(apply(deleted).unwrap_err().to_string().contains("已被创建"));
        assert_eq!(fs::read(root.join("file.txt")).unwrap(), b"recreated\n");
    }

    #[test]
    fn restore_deletes_added_file_and_recreates_deleted_nested_file() {
        let (_repo, _data, root, point) = fixture();
        fs::write(root.join("added.txt"), b"added after checkpoint\n").unwrap();
        let receipt = apply(plan(&root, &point, "added.txt")).unwrap();
        assert!(!root.join("added.txt").exists());
        assert_eq!(
            fs::read(receipt.path.join("before.bin")).unwrap(),
            b"added after checkpoint\n"
        );
        fs::remove_file(root.join("nested/deleted.txt")).unwrap();
        fs::remove_dir(root.join("nested")).unwrap();
        apply(plan(&root, &point, "nested/deleted.txt")).unwrap();
        assert_eq!(
            fs::read(root.join("nested/deleted.txt")).unwrap(),
            b"return me\n"
        );
    }

    #[test]
    fn restore_failure_rolls_back_and_records_it_without_touching_index() {
        let (_repo, _data, root, point) = fixture();
        fs::write(root.join("file.txt"), b"before failed restore\n").unwrap();
        let index = fs::read(root.join(".git/index")).unwrap();
        let err = apply_with(plan(&root, &point, "file.txt"), || {
            bail!("injected failure after write")
        })
        .unwrap_err();
        assert!(err.to_string().contains("rolled_back"), "{err:#}");
        assert_eq!(
            fs::read(root.join("file.txt")).unwrap(),
            b"before failed restore\n"
        );
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
        let dir = fs::read_dir(&point.store)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("restore-")
            })
            .unwrap();
        let result: Value =
            serde_json::from_slice(&fs::read(dir.join("result.json")).unwrap()).unwrap();
        assert_eq!(result["state"], "rolled_back");
        assert_eq!(
            fs::read(dir.join("before.bin")).unwrap(),
            b"before failed restore\n"
        );
    }

    #[test]
    fn restore_rejects_tampering_reserved_paths_hardlinks_and_locked_files() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_repo, _data, root, point) = fixture();
        fs::write(root.join("file.txt"), b"current\n").unwrap();
        let prepared = plan(&root, &point, "file.txt");
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(root.join("file.txt"))
            .unwrap();
        assert!(apply(prepared).is_err());
        drop(locked);
        let prepared = plan(&root, &point, "file.txt");
        let outside = tempfile::tempdir().unwrap();
        fs::hard_link(root.join("file.txt"), outside.path().join("alias.txt")).unwrap();
        assert!(apply(prepared).unwrap_err().to_string().contains("硬链接"));
        assert_eq!(
            fs::read(outside.path().join("alias.txt")).unwrap(),
            b"current\n"
        );
        fs::remove_file(outside.path().join("alias.txt")).unwrap();
        for invalid in [
            "../escape",
            ".git/config",
            ".git /config",
            "file.txt:stream",
            "CON.txt",
            "a/../b",
        ] {
            assert!(safe_relative(invalid).is_err(), "{invalid}");
        }
        fs::write(
            point
                .store
                .join("objects")
                .join(&point.files["file.txt"].hash),
            b"tampered",
        )
        .unwrap();
        let change = checkpoint_changes(&root, &point)
            .unwrap()
            .into_iter()
            .find(|c| c.path == "file.txt")
            .unwrap();
        assert!(
            prepare(&root, &point, &change)
                .unwrap_err()
                .to_string()
                .contains("摘要")
        );
        assert_eq!(fs::read(root.join("file.txt")).unwrap(), b"current\n");
    }

    #[test]
    fn restore_handle_prevents_concurrent_write_and_parent_rename() {
        let (_repo, _data, root, point) = fixture();
        fs::write(root.join("nested/deleted.txt"), b"current\n").unwrap();
        let file = root.join("nested/deleted.txt");
        let parent = root.join("nested");
        apply_with(plan(&root, &point, "nested/deleted.txt"), || {
            assert!(fs::write(&file, b"racing writer").is_err());
            assert!(fs::rename(&parent, root.join("moved")).is_err());
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(file).unwrap(), b"return me\n");
    }

    #[test]
    fn restore_failed_creation_removes_only_its_new_file_and_empty_parent() {
        let (_repo, _data, root, point) = fixture();
        fs::remove_file(root.join("nested/deleted.txt")).unwrap();
        fs::remove_dir(root.join("nested")).unwrap();
        let error = apply_with(plan(&root, &point, "nested/deleted.txt"), || {
            bail!("injected new-file failure")
        })
        .unwrap_err();
        assert!(error.to_string().contains("rolled_back"), "{error:#}");
        assert!(!root.join("nested").exists());
        assert!(unfinished(&point.store).unwrap().is_empty());
    }

    #[test]
    fn restore_restart_surfaces_unfinished_or_damaged_receipts() {
        let (_repo, _data, _root, point) = fixture();
        let dir = point.store.join("restore-interrupted-fixture");
        fs::create_dir(&dir).unwrap();
        record(&dir, "intent.json", json!({"state":"prepared"})).unwrap();
        assert_eq!(
            unfinished(&point.store).unwrap().as_slice(),
            std::slice::from_ref(&dir)
        );
        fs::write(dir.join("result.json"), b"partial JSON").unwrap();
        assert_eq!(
            unfinished(&point.store).unwrap().as_slice(),
            std::slice::from_ref(&dir)
        );
        fs::write(dir.join("result.json"), br#"{"state":"recovery_required"}"#).unwrap();
        assert_eq!(
            unfinished(&point.store).unwrap().as_slice(),
            std::slice::from_ref(&dir)
        );
        fs::write(dir.join("result.json"), br#"{"state":"committed"}"#).unwrap();
        assert!(unfinished(&point.store).unwrap().is_empty());
    }

    #[test]
    fn restore_rejects_parent_replaced_by_junction() {
        let (_repo, _data, root, point) = fixture();
        fs::write(root.join("nested/deleted.txt"), b"current\n").unwrap();
        let prepared = plan(&root, &point, "nested/deleted.txt");
        fs::remove_file(root.join("nested/deleted.txt")).unwrap();
        fs::remove_dir(root.join("nested")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("deleted.txt"), b"outside protected\n").unwrap();
        let link = root.join("nested");
        // mklink /J creates an unprivileged directory junction; both inputs
        // are generated temporary paths. Cleanup uses native RemoveDirectory.
        let out = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "junction fixture: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let err = apply(prepared).unwrap_err();
        assert!(err.to_string().contains("重解析点"), "{err:#}");
        assert_eq!(
            fs::read(outside.path().join("deleted.txt")).unwrap(),
            b"outside protected\n"
        );
        fs::remove_dir(link).unwrap();
    }
}
