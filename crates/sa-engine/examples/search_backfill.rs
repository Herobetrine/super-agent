//! Measure FTS backfill on a disposable copy of a journal.

use anyhow::{Context, Result, ensure};
use sa_engine::{db::Db, owner};
use sa_store::{DB_FILE, default_data_dir, journal::same_file, search};
use std::{
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    ensure!(
        args.next().as_deref() == Some("--data".as_ref()),
        "usage: search_backfill --data <journal-copy>"
    );
    let dir =
        PathBuf::from(args.next().context("missing journal-copy directory")?).canonicalize()?;
    ensure!(args.next().is_none(), "unexpected argument");
    let journal = dir
        .join(DB_FILE)
        .canonicalize()
        .context("journal copy does not exist")?;
    reject_live(&dir, &journal, &default_data_dir())?;
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        reject_live(
            &dir,
            &journal,
            &PathBuf::from(home).join(".local/share/superagent/control-room"),
        )?;
    }
    let _owner = owner::claim(&dir)?;
    let db = Db::open(&dir)?;
    let started = Instant::now();
    let mut longest = Duration::ZERO;
    let mut total = 0;
    loop {
        let start = Instant::now();
        let slice = db.tx(|q| search::backfill_slice(q.conn(), search::SLICE_EVENTS))?;
        if slice.events == 0 && slice.tickets == 0 {
            break;
        }
        longest = longest.max(start.elapsed());
        total += slice.events;
    }
    let elapsed = started.elapsed().as_secs_f64();
    let size = db.with(|q| Ok(search::allocated_bytes(q.conn())?))?;
    println!("events={total}");
    println!(
        "events_per_second={:.1}",
        total as f64 / elapsed.max(f64::EPSILON)
    );
    println!("total_seconds={elapsed:.3}");
    println!("index_bytes={size}");
    println!("longest_slice_ms={:.3}", longest.as_secs_f64() * 1000.0);
    Ok(())
}

fn reject_live(dir: &Path, journal: &Path, live: &Path) -> Result<()> {
    ensure!(
        live.canonicalize().ok().as_deref() != Some(dir),
        "refusing the default live journal",
    );
    let live_journal = live.join(DB_FILE);
    let live_file = match File::open(&live_journal) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", live_journal.display()));
        }
    };
    ensure!(
        !same_file(&File::open(journal)?, &live_file).context("compare journal file identities")?,
        "refusing the default live journal",
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejects_a_hardlink_to_the_live_journal() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let live = temp.path().join("live");
        let candidate = temp.path().join("candidate");
        fs::create_dir(&live)?;
        fs::create_dir(&candidate)?;
        let live_db = live.join(DB_FILE);
        let linked_db = candidate.join(DB_FILE);
        fs::write(&live_db, b"stand-in journal")?;
        fs::hard_link(&live_db, &linked_db)?;
        let candidate = candidate.canonicalize()?;
        let linked_db = linked_db.canonicalize()?;
        assert_ne!(live_db.canonicalize()?, linked_db);
        assert!(
            reject_live(&candidate, &linked_db, &live)
                .unwrap_err()
                .to_string()
                .contains("refusing")
        );
        fs::remove_file(&linked_db)?;
        fs::copy(&live_db, &linked_db)?;
        reject_live(&candidate, &linked_db, &live)?;
        Ok(())
    }
}
