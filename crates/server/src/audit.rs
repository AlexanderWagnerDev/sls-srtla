// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 AlexanderWagnerDev
//! Writes the access log without making the request wait for SQLite.
//!
//! A row per API and `/stats` request is part of the audit trail, but writing it
//! inside the request made every statistics poll take the database lock and
//! commit a transaction, on the few threads that serve all of HTTP. The rows go
//! through a queue instead; one thread stores them in batches, each batch in one
//! transaction. Nothing is sampled or merged: every request keeps its own row,
//! with the time of the request.

use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Mutex, MutexGuard};
use rusqlite::{Connection, params};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long the writer collects entries after the first one. A row is at most
/// this much behind its request in the database.
const COLLECT: Duration = Duration::from_millis(100);

/// Entries per transaction. It bounds how long the writer holds the connection
/// the control plane shares.
const BATCH: usize = 512;

/// Entries that may wait while the database cannot be written (a stalled disk,
/// another process holding its lock). About 30 MB; beyond it entries are
/// dropped and counted, because the log must not take the server down.
const MAX_QUEUED: usize = 200_000;

/// The longest pause before a batch that could not be stored is tried again.
const MAX_RETRY: Duration = Duration::from_secs(2);

/// How long [`AuditLog::flush`] waits for a database that is not answering.
const FLUSH_WAIT: Duration = Duration::from_secs(10);

/// One line of the access log.
#[derive(Debug, Clone)]
pub struct AccessRow {
    pub api_key_id: Option<i64>,
    /// The path without its query, which can hold a stats key.
    pub endpoint: String,
    pub method: String,
    pub ip: Option<IpAddr>,
    pub status: u16,
    /// Seconds since the Unix epoch.
    pub at: i64,
}

impl AccessRow {
    /// A row for a request that finished now.
    ///
    /// Endpoint and method are bounded before the row is queued, so a long
    /// attacker-controlled path cannot multiply up to the queue limit.
    #[must_use]
    pub fn now(endpoint: String, method: String, ip: IpAddr, status: u16) -> Self {
        let since = SystemTime::now().duration_since(UNIX_EPOCH);
        Self {
            api_key_id: None,
            endpoint: bounded(endpoint, MAX_ENDPOINT_BYTES),
            method: bounded(method, MAX_METHOD_BYTES),
            ip: Some(ip),
            status,
            at: since.map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)),
        }
    }
}

/// Longest endpoint or method kept in one access-log row.
const MAX_ENDPOINT_BYTES: usize = 512;
const MAX_METHOD_BYTES: usize = 32;

fn bounded(mut value: String, max: usize) -> String {
    if value.len() <= max {
        return value;
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value
}

#[derive(Debug)]
enum Entry {
    Access(AccessRow),
    /// An API key was used.
    KeyUsed(i64),
    /// Answer once everything queued before this is stored.
    Flush(Sender<()>),
}

/// The queue and its writer thread.
#[derive(Debug)]
pub struct AuditLog {
    /// `None` only while dropping: closing the queue ends the thread.
    tx: Option<Sender<Entry>>,
    thread: Option<std::thread::JoinHandle<()>>,
    shared: Arc<Shared>,
}

#[derive(Debug, Default)]
struct Shared {
    dropped: AtomicU64,
    /// The store is closing: give up on a database that cannot be written.
    closing: AtomicBool,
}

impl AuditLog {
    /// Start the writer on the store's connection. It cannot have its own:
    /// `PRAGMA data_version` reports writes by other connections, and every
    /// batch would look like an external change of the keys.
    ///
    /// # Errors
    /// Fails when the thread cannot be created.
    pub fn spawn(conn: Arc<Mutex<Connection>>) -> std::io::Result<Self> {
        let (tx, rx) = crossbeam_channel::unbounded();
        let shared = Arc::new(Shared::default());
        let writer = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("audit-log".into())
            .spawn(move || run(&rx, &conn, &writer))?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            shared,
        })
    }

    /// Queue one access log row. Never blocks.
    pub fn access(&self, row: AccessRow) {
        self.push(Entry::Access(row));
    }

    /// Queue the "last used" update of an API key. Never blocks.
    pub fn key_used(&self, id: i64) {
        self.push(Entry::KeyUsed(id));
    }

    /// Entries dropped because the database could not keep up.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// Wait until everything queued so far is stored, at most [`FLUSH_WAIT`].
    /// `false` when it is not.
    pub fn flush(&self) -> bool {
        let (done, wait) = crossbeam_channel::bounded(1);
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send(Entry::Flush(done)).is_ok())
            && wait.recv_timeout(FLUSH_WAIT).is_ok()
    }

    fn push(&self, entry: Entry) {
        let Some(tx) = &self.tx else { return };
        if tx.len() >= MAX_QUEUED || tx.send(entry).is_err() {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for AuditLog {
    fn drop(&mut self) {
        // The thread stores what is queued, then sees the closed queue.
        self.shared.closing.store(true, Ordering::Relaxed);
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(rx: &Receiver<Entry>, conn: &Mutex<Connection>, shared: &Shared) {
    let mut batch = Vec::with_capacity(BATCH);
    let mut reported = 0;
    while let Ok(first) = rx.recv() {
        // A flush covers only what is already queued.
        if !matches!(first, Entry::Flush(_)) {
            collect(rx);
        }
        batch.push(first);
        batch.extend(rx.try_iter().take(BATCH - 1));
        let mut pause = COLLECT;
        while let Err(e) = store(conn, &batch) {
            if pause == COLLECT {
                tracing::warn!(error = %e, "access log write failed; retrying");
            }
            report_dropped(shared, &mut reported);
            wait(pause, shared);
            pause = (pause * 2).min(MAX_RETRY);
            if shared.closing.load(Ordering::Relaxed) {
                // One last try, but no waiting for a database that stays away.
                if store(conn, &batch).is_ok() {
                    break;
                }
                tracing::warn!(entries = batch.len() + rx.len(), "access log not stored");
                return;
            }
        }
        for entry in batch.drain(..) {
            if let Entry::Flush(done) = entry {
                let _ = done.send(());
            }
        }
        report_dropped(shared, &mut reported);
    }
}

fn report_dropped(shared: &Shared, reported: &mut u64) {
    let now = shared.dropped.load(Ordering::Relaxed);
    if now > *reported {
        tracing::warn!(dropped = now - *reported, "access log behind; rows dropped");
        *reported = now;
    }
}

/// Sleep for `pause`, but not on while the store is closing.
fn wait(pause: Duration, shared: &Shared) {
    const STEP: Duration = Duration::from_millis(10);
    let mut waited = Duration::ZERO;
    while waited < pause && !shared.closing.load(Ordering::Relaxed) {
        std::thread::sleep(STEP);
        waited += STEP;
    }
}

/// Let entries gather, but not once a full batch is there.
fn collect(rx: &Receiver<Entry>) {
    const STEP: Duration = Duration::from_millis(10);
    let mut waited = Duration::ZERO;
    while waited < COLLECT && rx.len() < BATCH {
        std::thread::sleep(STEP);
        waited += STEP;
    }
}

fn store(conn: &Mutex<Connection>, batch: &[Entry]) -> Result<(), rusqlite::Error> {
    let mut conn = conn.lock();
    let tx = conn.transaction()?;
    {
        // The key may be deleted by now. Its rows then lose the reference, as the
        // table does for older ones; a violated constraint would hold up the log.
        let mut insert = tx.prepare_cached(
            "INSERT INTO access_logs(api_key_id, endpoint, method, ip_address, status, at) \
             VALUES ((SELECT id FROM api_keys WHERE id = ?1), ?2, ?3, ?4, ?5, \
              datetime(?6, 'unixepoch'))",
        )?;
        for entry in batch {
            match entry {
                Entry::Access(row) => {
                    insert.execute(params![
                        row.api_key_id,
                        row.endpoint,
                        row.method,
                        row.ip.map(|ip| ip.to_string()),
                        row.status,
                        row.at
                    ])?;
                }
                Entry::KeyUsed(id) => {
                    tx.execute(
                        "UPDATE api_keys SET last_used = datetime('now') WHERE id = ?1",
                        params![id],
                    )?;
                }
                Entry::Flush(_) => {}
            }
        }
    }
    tx.commit()?;
    // Under constant load the writer would take the lock right back; hand it to
    // whoever is waiting for it.
    MutexGuard::unlock_fair(conn);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> (tempfile::TempDir, Arc<crate::db::Store>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.db");
        let (store, _) = crate::db::Store::open(&path, true, false, false, None).unwrap();
        (dir, store)
    }

    fn row(n: usize) -> AccessRow {
        AccessRow {
            at: 1_700_000_000 + n as i64,
            ..AccessRow::now(
                format!("/stats/{n}"),
                "GET".into(),
                "192.0.2.7".parse().unwrap(),
                200,
            )
        }
    }

    fn count(path: &std::path::Path) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM access_logs", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn every_request_keeps_its_own_row_in_order_with_its_own_time() {
        let (dir, store) = log();
        // More than one batch, so the split between batches is covered.
        let total = BATCH * 3 + 7;
        for n in 0..total {
            store.audit().access(row(n));
        }
        store.audit().flush();
        let conn = Connection::open(dir.path().join("audit.db")).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT endpoint, method, ip_address, status, CAST(strftime('%s', at) AS INTEGER) \
                 FROM access_logs ORDER BY id",
            )
            .unwrap();
        let rows: Vec<(String, String, String, u16, i64)> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), total);
        for (n, got) in rows.into_iter().enumerate() {
            let at = 1_700_000_000 + n as i64;
            let want = (
                format!("/stats/{n}"),
                "GET".to_string(),
                "192.0.2.7".to_string(),
                200,
                at,
            );
            assert_eq!(got, want);
        }
        assert_eq!(store.audit().dropped(), 0);
    }

    #[test]
    fn closing_the_store_writes_what_is_still_queued() {
        let (dir, store) = log();
        for n in 0..20 {
            store.audit().access(row(n));
        }
        drop(store);
        assert_eq!(count(&dir.path().join("audit.db")), 20);
    }

    #[test]
    fn a_locked_database_never_blocks_a_request() {
        let (dir, store) = log();
        let other = Connection::open(dir.path().join("audit.db")).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let begun = std::time::Instant::now();
        for n in 0..100 {
            store.audit().access(row(n));
        }
        // SQLite would wait `busy_timeout` (5 s) for the other writer.
        assert!(begun.elapsed() < Duration::from_secs(2));
        other.execute_batch("COMMIT").unwrap();
        store.audit().flush();
        assert_eq!(count(&dir.path().join("audit.db")), 100);
    }

    #[test]
    fn rows_that_could_not_be_stored_are_stored_once_the_database_works_again() {
        let (dir, store) = log();
        let other = Connection::open(dir.path().join("audit.db")).unwrap();
        other
            .execute_batch("ALTER TABLE access_logs RENAME TO away")
            .unwrap();
        // More than one batch: the first waits for its retry, the rest behind it.
        let total = BATCH + 7;
        for n in 0..total {
            store.audit().access(row(n));
        }
        std::thread::sleep(COLLECT * 4);
        other
            .execute_batch("ALTER TABLE away RENAME TO access_logs")
            .unwrap();
        store.audit().flush();
        assert_eq!(count(&dir.path().join("audit.db")), total as i64);
        assert_eq!(store.audit().dropped(), 0);
    }

    #[test]
    fn rows_outlast_a_writer_that_holds_the_lock_longer_than_the_busy_timeout() {
        let (dir, store) = log();
        let other = Connection::open(dir.path().join("audit.db")).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        for n in 0..100 {
            store.audit().access(row(n));
        }
        // `busy_timeout` is 5 s, so the first attempt has failed by then.
        std::thread::sleep(Duration::from_secs(6));
        other.execute_batch("COMMIT").unwrap();
        assert!(store.audit().flush());
        assert_eq!(count(&dir.path().join("audit.db")), 100);
        assert_eq!(store.audit().dropped(), 0);
    }

    #[test]
    fn a_database_that_stays_broken_does_not_hold_up_closing() {
        let (dir, store) = log();
        Connection::open(dir.path().join("audit.db"))
            .unwrap()
            .execute_batch("DROP TABLE access_logs")
            .unwrap();
        store.audit().access(row(1));
        std::thread::sleep(COLLECT * 4);
        let begun = std::time::Instant::now();
        drop(store);
        assert!(begun.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_flush_reports_whether_everything_is_stored() {
        let (_dir, store) = log();
        store.audit().access(row(1));
        assert!(store.audit().flush());
    }

    #[test]
    fn a_row_of_a_deleted_api_key_is_stored_without_the_key() {
        let (dir, store) = log();
        store.audit().access(AccessRow {
            api_key_id: Some(4711),
            ..row(1)
        });
        store.audit().access(AccessRow {
            api_key_id: Some(1),
            ..row(2)
        });
        store.audit().flush();
        let ids: Vec<Option<i64>> = Connection::open(dir.path().join("audit.db"))
            .unwrap()
            .prepare("SELECT api_key_id FROM access_logs ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(ids, [None, Some(1)]);
    }

    #[test]
    fn a_long_endpoint_is_bounded_before_it_is_queued() {
        let endpoint = format!("/{}", "é".repeat(10_000));
        let row = AccessRow::now(endpoint, "G".repeat(100), "192.0.2.7".parse().unwrap(), 404);
        assert_eq!(row.endpoint.len(), MAX_ENDPOINT_BYTES - 1);
        assert!(row.endpoint.is_char_boundary(row.endpoint.len()));
        assert_eq!(row.method.len(), MAX_METHOD_BYTES);
        // An input within the bound is kept exactly.
        let row = AccessRow::now(
            "/api/v1/streams".into(),
            "GET".into(),
            "192.0.2.7".parse().unwrap(),
            200,
        );
        assert_eq!(row.endpoint, "/api/v1/streams");
        assert_eq!(row.method, "GET");
    }

    #[test]
    fn the_own_writes_do_not_look_like_an_external_change() {
        let (_dir, store) = log();
        let before = store.data_version().unwrap();
        store.audit().access(row(1));
        store.audit().flush();
        assert_eq!(store.data_version().unwrap(), before);
    }

    #[test]
    fn using_an_api_key_updates_last_used() {
        let (dir, store) = log();
        store.api_key_used(1, std::time::Instant::now());
        store.audit().flush();
        let used: Option<String> = Connection::open(dir.path().join("audit.db"))
            .unwrap()
            .query_row("SELECT last_used FROM api_keys WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(used.is_some());
    }
}
