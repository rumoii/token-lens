use super::{backup_schema, Clock, Error, Ledger, Result, Transaction, TransactionBehavior};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, path::Path};

#[derive(Serialize, Deserialize)]
pub(in crate::stats) struct FileOutput {
    pub records: Vec<Value>,
    pub notes: HashMap<String, i64>,
}

pub(in crate::stats) struct CachedFile {
    pub fingerprint: String,
    pub payload: Vec<u8>,
    pub replaces: Vec<String>,
}

pub(super) const SCHEMA: &str = include_str!("ingest_cache.sql");

pub(super) fn migrate(tx: &Transaction<'_>, path: &Path, clock: &Clock) -> Result<()> {
    let existing: Option<String> = tx.query_row(
        "SELECT name FROM sqlite_schema WHERE name COLLATE NOCASE IN
         ('ingest_files','ingest_file_replaces','ingest_pending_sources','ingest_run_files') LIMIT 1",
        [], |row| row.get(0),
    ).optional()?;
    if let Some(name) = existing {
        return Err(Error(
            crate::startup_error::StartupCode::LedgerCorrupt.message(format!(
                "账本结构版本为 6，但已有 v7 对象 {name}，请从已验证的备份恢复"
            )),
        ));
    }
    backup_schema(path, 6, clock)?;
    tx.execute_batch(SCHEMA)?;
    Ok(())
}

impl Ledger {
    pub(in crate::stats) fn cache_fingerprints(
        &self,
        source: &str,
    ) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT path,fingerprint FROM ingest_files WHERE source=?")?;
        let entries = stmt.query_map([source], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(entries.collect::<std::result::Result<_, _>>()?)
    }

    pub(in crate::stats) fn cached_file(
        &self,
        source: &str,
        path: &str,
    ) -> Result<(Option<FileOutput>, usize)> {
        let payload: Option<Vec<u8>> = self
            .db
            .prepare_cached("SELECT payload FROM ingest_files WHERE source=? AND path=?")?
            .query_row(params![source, path], |row| row.get(0))
            .optional()?;
        let bytes = payload.as_ref().map_or(0, Vec::len);
        Ok((
            payload.and_then(|bytes| serde_json::from_slice(&bytes).ok()),
            bytes,
        ))
    }

    pub(in crate::stats) fn cache_needs_replay(&self, source: &str) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM ingest_pending_sources WHERE source=?1)
              OR EXISTS(
                SELECT 1 FROM ingest_file_replaces r
                JOIN usage_records u ON u.record_key=r.target
                WHERE r.source=?1 AND u.active=1
              )",
            )?
            .query_row([source], |row| row.get(0))?)
    }

    pub(in crate::stats) fn cache_begin_source(&self, source: &str, remove: &[&str]) -> Result<()> {
        let transaction = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        transaction
            .prepare_cached("INSERT OR IGNORE INTO ingest_pending_sources(source) VALUES (?)")?
            .execute([source])?;
        for path in remove {
            Self::write_ingest_file(&transaction, source, path, None)?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub(in crate::stats) fn cache_finish_source(&self, source: &str) -> Result<()> {
        self.db
            .prepare_cached("DELETE FROM ingest_pending_sources WHERE source=?")?
            .execute([source])?;
        Ok(())
    }

    pub(in crate::stats) fn write_ingest_file(
        transaction: &Transaction<'_>,
        source: &str,
        path: &str,
        cached: Option<&CachedFile>,
    ) -> Result<()> {
        if let Some(cached) = cached {
            transaction.prepare_cached(
                "INSERT INTO ingest_files(source,path,fingerprint,payload) VALUES (?,?,?,?)
                 ON CONFLICT(source,path) DO UPDATE SET fingerprint=excluded.fingerprint,payload=excluded.payload",
            )?.execute(params![source, path, cached.fingerprint, cached.payload])?;
            transaction
                .prepare_cached("DELETE FROM ingest_file_replaces WHERE source=? AND path=?")?
                .execute(params![source, path])?;
            let mut insert = transaction.prepare_cached(
                "INSERT OR IGNORE INTO ingest_file_replaces(source,path,target) VALUES (?,?,?)",
            )?;
            for target in &cached.replaces {
                insert.execute(params![source, path, target])?;
            }
        } else {
            transaction
                .prepare_cached("DELETE FROM ingest_files WHERE source=? AND path=?")?
                .execute(params![source, path])?;
        }
        Ok(())
    }

    pub(in crate::stats) fn mark_ingest_file(
        transaction: &Transaction<'_>,
        source: &str,
        path: &str,
        fingerprint: &str,
    ) -> Result<()> {
        transaction
            .prepare_cached("UPDATE ingest_files SET fingerprint=? WHERE source=? AND path=?")?
            .execute(params![fingerprint, source, path])?;
        Ok(())
    }
}
