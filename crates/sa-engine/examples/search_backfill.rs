//! Measure FTS backfill on a disposable copy of a journal.

use anyhow::{Context, Result, ensure};
use sa_engine::{db::Db, owner};
use sa_store::{DB_FILE, default_data_dir, search};
use std::{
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
        live.canonicalize().ok().as_deref() != Some(dir)
            && live.join(DB_FILE).canonicalize().ok().as_deref() != Some(journal),
        "refusing the default live journal",
    );
    Ok(())
}
