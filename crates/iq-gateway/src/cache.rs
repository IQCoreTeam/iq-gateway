use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::auth::{AdminOperatorSender, public_reader};
use crate::metrics::GatewayMetrics;
use crate::site::is_sha256_hex;
use crate::verified::{VerifiedControllers, VerifiedEntryKind};

pub const MAX_SEARCH_QUERY_CHARS: usize = 256;
pub const MAX_SEARCH_TOKENS: usize = 16;
pub const VACUUM_BUSY_TIMEOUT_MS: i64 = 5_000;

/// Explicit per-type cache TTLs in seconds.
pub const TTL_ROWS_SECS: u64 = 300;
pub const TTL_INDEX_SECS: u64 = 120;
pub const TTL_SNS_SECS: u64 = 1800;
pub const TTL_ENS_SECS: u64 = 300;
pub const TTL_USER_SECS: u64 = 120;
pub const TTL_PERMANENT_MISS_SECS: u64 = 300;
const MEM_CACHE_MAX_ENTRIES: usize = 2048;
const MAX_NON_ROW_SIGS_PER_TABLE: i64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheEntryType {
    Data,
    Img,
    Media,
    View,
    Site,
    SiteFile,
    Rows,
    Index,
    Sns,
    Ens,
    User,
    Meta,
}

impl CacheEntryType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Data => "data",
            Self::Img => "img",
            Self::Media => "media",
            Self::View => "view",
            Self::Site => "site",
            Self::SiteFile => "site-file",
            Self::Rows => "rows",
            Self::Index => "index",
            Self::Sns => "sns",
            Self::Ens => "ens",
            Self::User => "user",
            Self::Meta => "meta",
        }
    }

    pub fn ttl_secs(self) -> Option<u64> {
        match self {
            Self::Rows => Some(TTL_ROWS_SECS),
            Self::Index => Some(TTL_INDEX_SECS),
            Self::Sns => Some(TTL_SNS_SECS),
            Self::Ens => Some(TTL_ENS_SECS),
            Self::User => Some(TTL_USER_SECS),
            Self::Data
            | Self::Img
            | Self::Media
            | Self::View
            | Self::Site
            | Self::SiteFile
            | Self::Meta => None,
        }
    }

    pub fn verified_kind(self) -> VerifiedEntryKind {
        match self {
            Self::Rows | Self::Index => VerifiedEntryKind::KindRowsCompactRef,
            Self::Sns | Self::Ens => VerifiedEntryKind::KindSnsRecord,
            Self::Data
            | Self::Img
            | Self::Media
            | Self::View
            | Self::Site
            | Self::SiteFile
            | Self::User
            | Self::Meta => VerifiedEntryKind::KindImmutableBlob,
        }
    }
}

/// Three-state negative-cache lattice:
/// - `Found(T)` is cacheable according to entry TTL.
/// - `PermanentMiss` (confirmed absent or failed on chain) may enter short negative cache.
/// - `TransientError` (429, 503, network timeout) is NEVER persisted to memory or disk cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome<T> {
    Found(T),
    PermanentMiss,
    TransientError(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockedEntry {
    pub target_id: String,
    pub reason: String,
    pub blocked_by: String,
    pub blocked_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub key: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    pub size: u64,
    pub sha256: String,
    pub created_at: i64,
    pub last_accessed: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheManifest {
    pub version: u32,
    pub generated_at: i64,
    pub total_entries: u64,
    pub total_bytes: u64,
    pub entries: Vec<ManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheStats {
    pub entries: u64,
    pub total_bytes: u64,
    pub max_bytes: u64,
    pub blocked_count: u64,
    pub durable_rows: u64,
    pub dedup_entries: u64,
    pub dedup_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentDedupEntry {
    pub sha256: String,
    pub network: String,
    pub tx_sig: String,
    pub mime: String,
    pub byte_length: u64,
    pub indexed_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaDiskMeta {
    pub mime: String,
    pub byte_length: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MediaDiskRecord {
    pub bin_path: PathBuf,
    pub mime: String,
    pub byte_length: u64,
    pub sha256: String,
    pub filename: Option<String>,
}

pub struct MediaWriteTarget {
    pub network: String,
    pub id: String,
    pub full_key: String,
    pub rel_bin_path: String,
    pub bin_tmp_path: PathBuf,
    pub bin_final_path: PathBuf,
    pub meta_tmp_path: PathBuf,
    pub meta_final_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: String,
    pub kind: String,
    pub network: String,
    pub title: String,
    pub body: String,
    pub tx_id: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DurableRowRecord {
    pub network: String,
    pub dbroot: String,
    pub table_name: String,
    pub tx_id: String,
    pub signer: Option<String>,
    pub block_time: Option<i64>,
    pub row_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvmTableSyncState {
    pub network: String,
    pub dbroot: String,
    pub table_name: String,
    pub synced_from_block: u64,
    pub synced_to_block: u64,
    pub complete: bool,
}

/// Canonical network-isolated signer index key (`${network}:${addr_lower}`).
pub fn evm_signer_scope_key(network: &str, signer: &str) -> String {
    format!("{}:{}", network.trim(), signer.trim().to_ascii_lowercase())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefIndexRecord {
    pub sig: String,
    pub network: String,
    pub writer: Option<String>,
    pub table_pda: Option<String>,
    pub ref_key: Option<String>,
    pub instruction: Option<String>,
    pub kind: Option<String>,
    pub slot: Option<u64>,
    pub block_time: Option<i64>,
    pub metadata_json: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RefQueryFilter {
    pub writers: Vec<String>,
    pub tables: Vec<String>,
    pub ref_keys: Vec<String>,
    pub instructions: Vec<String>,
    pub kinds: Vec<String>,
    pub slot_min: Option<u64>,
    pub slot_max: Option<u64>,
    pub block_time_min: Option<i64>,
    pub block_time_max: Option<i64>,
    pub sort_asc: bool,
    pub limit: usize,
    pub offset: usize,
    pub include_metadata: bool,
}

#[derive(Debug, Clone)]
pub struct SessionChunkRecord {
    pub session_pda: String,
    pub writer: String,
    pub chunk_index: u32,
    pub chunk_text: String,
    pub tx_sig: String,
    pub slot: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefQueryStats {
    pub total_items: u64,
    pub sig_slots_count: u64,
    pub distinct_writers: u64,
    pub distinct_tables: u64,
}

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("content blocked under HTTP 451: {0}")]
    Blocked451(String),
    #[error("snapshot already in progress")]
    SnapshotConflict,
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("lock poisoned")]
    LockPoisoned,
    #[error("invalid search query: {0}")]
    InvalidQuery(String),
    #[error("snapshot vacuum failed: {0}")]
    SnapshotFailed(String),
}

#[derive(Debug, Clone)]
enum MemValue {
    Bytes(Vec<u8>),
    PermanentMiss,
}

#[derive(Debug, Clone)]
struct MemEntry {
    value: MemValue,
    expires_at: Option<i64>,
    last_used: u64,
}

pub struct CacheStore {
    cache_dir: PathBuf,
    db_path: PathBuf,
    max_bytes: u64,
    conn: Mutex<Connection>,
    mem: Mutex<HashMap<String, MemEntry>>,
    mem_clock: AtomicU64,
    tracked_bytes: AtomicU64,
    tracked_entries: AtomicU64,
    media_write_seq: AtomicU64,
    metrics: Arc<GatewayMetrics>,
    verified: Arc<VerifiedControllers>,
}

impl CacheStore {
    pub fn open(
        cache_dir: PathBuf,
        max_bytes: u64,
        metrics: Arc<GatewayMetrics>,
        verified: Arc<VerifiedControllers>,
    ) -> Result<Self, CacheError> {
        fs::create_dir_all(&cache_dir)?;
        let db_path = cache_dir.join("cache.db");
        let mut conn = Connection::open(&db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(Duration::from_millis(
            u64::try_from(VACUUM_BUSY_TIMEOUT_MS).unwrap_or(5_000),
        ))?;

        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS cache_entries (
                key TEXT PRIMARY KEY,
                type TEXT NOT NULL,
                target_id TEXT NOT NULL,
                path TEXT NOT NULL,
                size INTEGER NOT NULL,
                sha256 TEXT NOT NULL,
                expires_at INTEGER,
                created_at INTEGER NOT NULL,
                last_accessed INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_cache_entries_lru ON cache_entries(last_accessed ASC);
            CREATE INDEX IF NOT EXISTS idx_cache_entries_target ON cache_entries(target_id);

            CREATE TABLE IF NOT EXISTS blocked_content (
                target_id TEXT PRIMARY KEY,
                reason TEXT NOT NULL,
                blocked_by TEXT NOT NULL,
                blocked_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS durable_row_index (
                network TEXT NOT NULL,
                dbroot TEXT NOT NULL,
                table_name TEXT NOT NULL,
                tx_id TEXT NOT NULL,
                signer TEXT,
                block_time INTEGER,
                row_json TEXT NOT NULL,
                PRIMARY KEY (network, dbroot, table_name, tx_id)
            );
            CREATE INDEX IF NOT EXISTS idx_durable_rows_table
                ON durable_row_index(network, dbroot, table_name, block_time DESC);

            CREATE TABLE IF NOT EXISTS solana_table_non_row_sigs (
                table_pda TEXT NOT NULL,
                tx_sig TEXT NOT NULL,
                recorded_at INTEGER NOT NULL,
                PRIMARY KEY (table_pda, tx_sig)
            );
            CREATE INDEX IF NOT EXISTS idx_solana_table_non_row_recorded
                ON solana_table_non_row_sigs(table_pda, recorded_at DESC);

            CREATE TABLE IF NOT EXISTS solana_table_sync_state (
                table_pda TEXT PRIMARY KEY,
                head_sig TEXT NOT NULL,
                scanned_limit INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS evm_table_sync_state (
                network TEXT NOT NULL,
                dbroot TEXT NOT NULL,
                table_name TEXT NOT NULL,
                synced_from_block INTEGER NOT NULL,
                synced_to_block INTEGER NOT NULL,
                complete INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (network, dbroot, table_name)
            );

            CREATE TABLE IF NOT EXISTS evm_signer_index (
                scope_key TEXT NOT NULL,
                network TEXT NOT NULL,
                signer_lower TEXT NOT NULL,
                tx_hash TEXT NOT NULL,
                block_number INTEGER,
                block_time INTEGER,
                recorded_at INTEGER NOT NULL,
                PRIMARY KEY (scope_key, tx_hash)
            );
            CREATE INDEX IF NOT EXISTS idx_evm_signer_scope_recent
                ON evm_signer_index(scope_key, recorded_at DESC, tx_hash DESC);

            CREATE TABLE IF NOT EXISTS content_dedup (
                sha256 TEXT NOT NULL,
                network TEXT NOT NULL,
                tx_sig TEXT NOT NULL,
                mime TEXT NOT NULL,
                byte_length INTEGER NOT NULL,
                indexed_at INTEGER NOT NULL,
                PRIMARY KEY (sha256, network)
            );
            CREATE INDEX IF NOT EXISTS idx_content_dedup_network
                ON content_dedup(network);
            CREATE INDEX IF NOT EXISTS idx_content_dedup_tx_sig
                ON content_dedup(tx_sig);

            CREATE TABLE IF NOT EXISTS sig_slots (
                sig TEXT PRIMARY KEY,
                slot INTEGER NOT NULL,
                block_time INTEGER,
                updated_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sig_slots_slot
                ON sig_slots(slot DESC);

            CREATE TABLE IF NOT EXISTS ref_index (
                sig TEXT NOT NULL,
                network TEXT NOT NULL,
                writer TEXT,
                table_pda TEXT,
                ref_key TEXT,
                instruction TEXT,
                kind TEXT,
                slot INTEGER,
                block_time INTEGER,
                metadata_json TEXT,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (sig, network)
            );
            CREATE INDEX IF NOT EXISTS idx_ref_index_slot
                ON ref_index(slot DESC, sig DESC);
            CREATE INDEX IF NOT EXISTS idx_ref_index_writer
                ON ref_index(writer);
            CREATE INDEX IF NOT EXISTS idx_ref_index_table
                ON ref_index(table_pda);
            CREATE INDEX IF NOT EXISTS idx_ref_index_kind
                ON ref_index(kind);

            CREATE TABLE IF NOT EXISTS session_chunks (
                session_pda TEXT NOT NULL,
                writer TEXT NOT NULL,
                chunk_index INTEGER NOT NULL,
                chunk_text TEXT NOT NULL,
                tx_sig TEXT NOT NULL,
                slot INTEGER,
                updated_at INTEGER NOT NULL,
                PRIMARY KEY (session_pda, writer, chunk_index)
            );
            CREATE INDEX IF NOT EXISTS idx_session_chunks_sig
                ON session_chunks(tx_sig);

            CREATE TABLE IF NOT EXISTS catalog_entries (
                rowid INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT UNIQUE NOT NULL,
                kind TEXT NOT NULL,
                network TEXT NOT NULL,
                title TEXT NOT NULL,
                body TEXT NOT NULL,
                tx_id TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS catalog_fts USING fts5(
                id,
                title,
                body,
                content='catalog_entries',
                content_rowid='rowid'
            );

            CREATE TRIGGER IF NOT EXISTS catalog_entries_ai AFTER INSERT ON catalog_entries BEGIN
                INSERT INTO catalog_fts(rowid, id, title, body)
                VALUES (new.rowid, new.id, new.title, new.body);
            END;

            CREATE TRIGGER IF NOT EXISTS catalog_entries_ad AFTER DELETE ON catalog_entries BEGIN
                INSERT INTO catalog_fts(catalog_fts, rowid, id, title, body)
                VALUES('delete', old.rowid, old.id, old.title, old.body);
            END;

            CREATE TRIGGER IF NOT EXISTS catalog_entries_au AFTER UPDATE ON catalog_entries BEGIN
                INSERT INTO catalog_fts(catalog_fts, rowid, id, title, body)
                VALUES('delete', old.rowid, old.id, old.title, old.body);
                INSERT INTO catalog_fts(rowid, id, title, body)
                VALUES (new.rowid, new.id, new.title, new.body);
            END;
            ",
        )?;

        migrate_content_dedup_if_legacy(&mut conn)?;

        let (initial_entries, initial_bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM cache_entries",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        Ok(Self {
            cache_dir,
            db_path,
            max_bytes: max_bytes.max(1024),
            conn: Mutex::new(conn),
            mem: Mutex::new(HashMap::new()),
            mem_clock: AtomicU64::new(1),
            tracked_bytes: AtomicU64::new(u64::try_from(initial_bytes).unwrap_or(0)),
            tracked_entries: AtomicU64::new(u64::try_from(initial_entries).unwrap_or(0)),
            media_write_seq: AtomicU64::new(1),
            metrics,
            verified,
        })
    }

    pub fn tracked_disk_bytes(&self) -> u64 {
        self.tracked_bytes.load(Ordering::Relaxed)
    }

    pub fn tracked_entry_count(&self) -> u64 {
        self.tracked_entries.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> Result<CacheStats, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let blocked_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM blocked_content", [], |r| r.get(0))?;
        let durable_rows: i64 =
            conn.query_row("SELECT COUNT(*) FROM durable_row_index", [], |r| r.get(0))?;
        let (dedup_entries, dedup_bytes): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(byte_length), 0) FROM content_dedup",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(CacheStats {
            entries: self.tracked_entry_count(),
            total_bytes: self.tracked_disk_bytes(),
            max_bytes: self.max_bytes,
            blocked_count: u64::try_from(blocked_count).unwrap_or(0),
            durable_rows: u64::try_from(durable_rows).unwrap_or(0),
            dedup_entries: u64::try_from(dedup_entries).unwrap_or(0),
            dedup_bytes: u64::try_from(dedup_bytes).unwrap_or(0),
        })
    }

    pub fn is_blocked(&self, target_id: &str) -> Result<Option<BlockedEntry>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let found = conn
            .query_row(
                "SELECT target_id, reason, blocked_by, blocked_at FROM blocked_content WHERE target_id = ?1",
                params![target_id],
                |row| {
                    Ok(BlockedEntry {
                        target_id: row.get(0)?,
                        reason: row.get(1)?,
                        blocked_by: row.get(2)?,
                        blocked_at: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(found)
    }

    pub fn block_content(
        &self,
        admin: &AdminOperatorSender,
        target_id: &str,
        reason: &str,
    ) -> Result<BlockedEntry, CacheError> {
        let _ = self.verified.verify_admin_deny_451(admin);
        let now = now_unix_secs();
        let entry = BlockedEntry {
            target_id: target_id.to_string(),
            reason: reason.to_string(),
            blocked_by: "admin".to_string(),
            blocked_at: now,
        };

        let removed_paths: Vec<(String, i64)>;
        {
            let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
            conn.execute(
                "INSERT INTO blocked_content(target_id, reason, blocked_by, blocked_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(target_id) DO UPDATE SET
                   reason = excluded.reason,
                   blocked_by = excluded.blocked_by,
                   blocked_at = excluded.blocked_at",
                params![
                    entry.target_id,
                    entry.reason,
                    entry.blocked_by,
                    entry.blocked_at
                ],
            )?;

            let mut stmt = conn.prepare(
                "SELECT path, size FROM cache_entries WHERE target_id = ?1 OR key = ?1 OR key LIKE ?2",
            )?;
            let suffix_pattern = format!("%:{target_id}");
            let rows = stmt.query_map(params![target_id, suffix_pattern], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            let mut paths = Vec::new();
            for row in rows {
                paths.push(row?);
            }
            removed_paths = paths;
            drop(stmt);

            let suffix_pattern_del = format!("%:{target_id}");
            conn.execute(
                "DELETE FROM cache_entries WHERE target_id = ?1 OR key = ?1 OR key LIKE ?2",
                params![target_id, suffix_pattern_del],
            )?;
            conn.execute(
                "DELETE FROM catalog_entries WHERE tx_id = ?1 OR id = ?1",
                params![target_id],
            )?;
            conn.execute(
                "DELETE FROM content_dedup WHERE tx_sig = ?1",
                params![target_id],
            )?;
            conn.execute("DELETE FROM ref_index WHERE sig = ?1", params![target_id])?;
            conn.execute(
                "DELETE FROM session_chunks WHERE tx_sig = ?1 OR session_pda = ?1",
                params![target_id],
            )?;
            conn.execute(
                "DELETE FROM durable_row_index WHERE tx_id = ?1 OR table_name = ?1",
                params![target_id],
            )?;
            conn.execute(
                "DELETE FROM evm_signer_index WHERE tx_hash = ?1",
                params![target_id],
            )?;
        }

        let mut removed_bytes: u64 = 0;
        let removed_count = u64::try_from(removed_paths.len()).unwrap_or(0);
        for (rel_path, size) in removed_paths {
            remove_cache_file_and_meta(&self.cache_dir, &rel_path);
            removed_bytes = removed_bytes.saturating_add(u64::try_from(size).unwrap_or(0));
        }
        self.sub_tracked(removed_count, removed_bytes);

        if let Ok(mut mem) = self.mem.lock() {
            mem.retain(|k, _| k != target_id && !k.ends_with(&format!(":{target_id}")));
        }

        Ok(entry)
    }

    pub fn unblock_content(
        &self,
        _admin: &AdminOperatorSender,
        target_id: &str,
    ) -> Result<bool, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let deleted = conn.execute(
            "DELETE FROM blocked_content WHERE target_id = ?1",
            params![target_id],
        )?;
        Ok(deleted > 0)
    }

    pub fn list_blocked(&self) -> Result<Vec<BlockedEntry>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT target_id, reason, blocked_by, blocked_at FROM blocked_content ORDER BY blocked_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(BlockedEntry {
                target_id: row.get(0)?,
                reason: row.get(1)?,
                blocked_by: row.get(2)?,
                blocked_at: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Reads an entry from L1 memory or L2 SQLite/disk, honoring HTTP 451 denial,
    /// per-type TTL expiry, and negative-cache permanent misses.
    pub fn get_blob(
        &self,
        entry_type: CacheEntryType,
        target_id: &str,
        key: &str,
    ) -> Result<Option<ReadOutcome<Vec<u8>>>, CacheError> {
        if self.is_blocked(target_id)?.is_some() {
            self.metrics
                .moderation_blocked_451_total
                .fetch_add(1, Ordering::Relaxed);
            return Err(CacheError::Blocked451(target_id.to_string()));
        }

        let now = now_unix_secs();
        let full_key = format!("{}:{key}", entry_type.as_str());

        if let Ok(mut mem) = self.mem.lock()
            && let Some(entry) = mem.get_mut(&full_key)
        {
            if entry.expires_at.is_some_and(|exp| now >= exp) {
                mem.remove(&full_key);
            } else {
                entry.last_used = self.mem_clock.fetch_add(1, Ordering::Relaxed);
                return match &entry.value {
                    MemValue::Bytes(bytes) => {
                        self.metrics
                            .cache_hits_total
                            .fetch_add(1, Ordering::Relaxed);
                        Ok(Some(ReadOutcome::Found(bytes.clone())))
                    }
                    MemValue::PermanentMiss => {
                        self.metrics
                            .cache_negative_hits_total
                            .fetch_add(1, Ordering::Relaxed);
                        Ok(Some(ReadOutcome::PermanentMiss))
                    }
                };
            }
        }

        let disk_record: Option<(String, Option<i64>, i64)> = {
            let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
            conn.query_row(
                "SELECT path, expires_at, size FROM cache_entries WHERE key = ?1",
                params![full_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
        };

        if let Some((rel_path, expires_at, size)) = disk_record {
            if expires_at.is_some_and(|exp| now >= exp) {
                self.delete_entry_internal(&full_key, &rel_path, size)?;
                return Ok(None);
            }
            let abs_path = self.cache_dir.join(&rel_path);
            if let Ok(bytes) = fs::read(&abs_path) {
                if let Ok(conn) = self.conn.lock() {
                    let _ = conn.execute(
                        "UPDATE cache_entries SET last_accessed = ?1 WHERE key = ?2",
                        params![now, full_key],
                    );
                }
                if let Ok(mut mem) = self.mem.lock() {
                    self.insert_mem_bounded(
                        &mut mem,
                        full_key,
                        MemValue::Bytes(bytes.clone()),
                        expires_at,
                        now,
                    );
                }
                self.metrics
                    .cache_hits_total
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(Some(ReadOutcome::Found(bytes)));
            }
        }

        self.metrics
            .cache_misses_total
            .fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }

    fn insert_mem_bounded(
        &self,
        mem: &mut HashMap<String, MemEntry>,
        key: String,
        value: MemValue,
        expires_at: Option<i64>,
        now: i64,
    ) {
        if !mem.contains_key(&key) && mem.len() >= MEM_CACHE_MAX_ENTRIES {
            mem.retain(|_, entry| !entry.expires_at.is_some_and(|exp| now >= exp));
            while mem.len() >= MEM_CACHE_MAX_ENTRIES {
                let Some(lru_key) = mem
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                mem.remove(&lru_key);
            }
        }
        let last_used = self.mem_clock.fetch_add(1, Ordering::Relaxed);
        mem.insert(
            key,
            MemEntry {
                value,
                expires_at,
                last_used,
            },
        );
    }

    /// Persists a `PermanentMiss` into short-lived negative L1 memory cache ONLY.
    /// `TransientError` is structurally excluded from this method so transient RPC
    /// outages (429/503/timeout) can NEVER poison the cache.
    pub fn record_permanent_miss(&self, entry_type: CacheEntryType, key: &str) {
        let now = now_unix_secs();
        let full_key = format!("{}:{key}", entry_type.as_str());
        let exp = now.saturating_add(i64::try_from(TTL_PERMANENT_MISS_SECS).unwrap_or(300));
        if let Ok(mut mem) = self.mem.lock() {
            self.insert_mem_bounded(&mut mem, full_key, MemValue::PermanentMiss, Some(exp), now);
        }
    }

    /// Race-free `write_unless_denied`: verifies `target_id` is NOT in `blocked_content`
    /// under the SQLite connection lock BEFORE committing the blob and row, enforcing
    /// bounded O(1) disk size pruning without touching `durable_row_index`.
    pub fn write_unless_denied(
        &self,
        entry_type: CacheEntryType,
        target_id: &str,
        key: &str,
        bytes: &[u8],
    ) -> Result<String, CacheError> {
        let now = now_unix_secs();
        let full_key = format!("{}:{key}", entry_type.as_str());
        let expires_at = entry_type
            .ttl_secs()
            .map(|ttl| now.saturating_add(i64::try_from(ttl).unwrap_or(60)));
        let digest_hex = hex::encode(Sha256::digest(bytes));
        let key_hash = cache_key_hash(&full_key);
        let ext = if matches!(
            entry_type,
            CacheEntryType::Img | CacheEntryType::Media | CacheEntryType::SiteFile
        ) {
            "bin"
        } else {
            "json"
        };
        let rel_dir = PathBuf::from(entry_type.as_str());
        let rel_path = rel_dir.join(format!("{key_hash}.{ext}"));
        let rel_path_str = rel_path.to_string_lossy().to_string();
        let abs_dir = self.cache_dir.join(&rel_dir);
        let abs_path = self.cache_dir.join(&rel_path);
        let new_size = u64::try_from(bytes.len()).unwrap_or(0);
        let new_size_i64 = i64::try_from(new_size).unwrap_or(i64::MAX);

        let reader = public_reader();

        {
            let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
            let is_denied: Option<String> = conn
                .query_row(
                    "SELECT target_id FROM blocked_content WHERE target_id = ?1",
                    params![target_id],
                    |r| r.get(0),
                )
                .optional()?;
            if is_denied.is_some() {
                let _ = self.verified.verify_key_single_flight_write(
                    &reader,
                    0,
                    entry_type.verified_kind(),
                    true,
                    None,
                    1,
                );
                self.metrics
                    .moderation_blocked_451_total
                    .fetch_add(1, Ordering::Relaxed);
                return Err(CacheError::Blocked451(target_id.to_string()));
            }

            let existing_size: Option<i64> = conn
                .query_row(
                    "SELECT size FROM cache_entries WHERE key = ?1",
                    params![full_key],
                    |r| r.get(0),
                )
                .optional()?;

            fs::create_dir_all(&abs_dir)?;
            let tmp_path = abs_dir.join(format!("{key_hash}.{ext}.tmp"));
            fs::write(&tmp_path, bytes)?;
            fs::rename(&tmp_path, &abs_path)?;

            conn.execute(
                "INSERT INTO cache_entries(key, type, target_id, path, size, sha256, expires_at, created_at, last_accessed)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(key) DO UPDATE SET
                   path = excluded.path,
                   size = excluded.size,
                   sha256 = excluded.sha256,
                   expires_at = excluded.expires_at,
                   last_accessed = excluded.last_accessed",
                params![
                    full_key,
                    entry_type.as_str(),
                    target_id,
                    rel_path_str,
                    new_size_i64,
                    digest_hex,
                    expires_at,
                    now,
                    now
                ],
            )?;

            match existing_size {
                Some(old) => {
                    let old_u64 = u64::try_from(old).unwrap_or(0);
                    if new_size >= old_u64 {
                        self.tracked_bytes
                            .fetch_add(new_size - old_u64, Ordering::Relaxed);
                    } else {
                        self.sub_tracked(0, old_u64 - new_size);
                    }
                }
                None => {
                    self.tracked_entries.fetch_add(1, Ordering::Relaxed);
                    self.tracked_bytes.fetch_add(new_size, Ordering::Relaxed);
                }
            }

            self.prune_if_needed_locked(&conn, &full_key)?;
        }

        let units = i64::try_from((new_size / 1024).clamp(1, 90)).unwrap_or(1);
        let _ = self.verified.verify_key_single_flight_write(
            &reader,
            0,
            entry_type.verified_kind(),
            false,
            None,
            units,
        );

        if let Ok(mut mem) = self.mem.lock() {
            self.insert_mem_bounded(
                &mut mem,
                full_key,
                MemValue::Bytes(bytes.to_vec()),
                expires_at,
                now,
            );
        }

        Ok(digest_hex)
    }

    pub fn invalidate_prefix(&self, entry_type: CacheEntryType, prefix: &str) {
        let full_prefix = format!("{}:{prefix}", entry_type.as_str());
        if let Ok(mut mem) = self.mem.lock() {
            mem.retain(|k, _| !k.starts_with(&full_prefix));
        }
        let like_pattern = format!("{full_prefix}%");
        let removed_paths: Vec<(String, i64)> = if let Ok(conn) = self.conn.lock() {
            let mut found = Vec::new();
            if let Ok(mut stmt) =
                conn.prepare("SELECT path, size FROM cache_entries WHERE key LIKE ?1")
                && let Ok(rows) = stmt.query_map(params![like_pattern], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
            {
                for row in rows.flatten() {
                    found.push(row);
                }
            }
            let _ = conn.execute(
                "DELETE FROM cache_entries WHERE key LIKE ?1",
                params![like_pattern],
            );
            found
        } else {
            Vec::new()
        };
        let mut removed_bytes = 0_u64;
        let removed_count = u64::try_from(removed_paths.len()).unwrap_or(0);
        for (rel_path, size) in removed_paths {
            remove_cache_file_and_meta(&self.cache_dir, &rel_path);
            removed_bytes = removed_bytes.saturating_add(u64::try_from(size).unwrap_or(0));
        }
        self.sub_tracked(removed_count, removed_bytes);
    }

    /// Allocates unique atomic temporary and final paths (`media/<hash>.bin` + `.meta.json`)
    /// for streaming decoded media directly to disk without holding the full blob in RAM.
    pub fn prepare_media_write(
        &self,
        network: &str,
        id: &str,
    ) -> Result<MediaWriteTarget, CacheError> {
        let full_key = format!("media:{network}:{id}");
        let key_hash = cache_key_hash(&full_key);
        let rel_dir = PathBuf::from(CacheEntryType::Media.as_str());
        let abs_dir = self.cache_dir.join(&rel_dir);
        fs::create_dir_all(&abs_dir)?;
        let seq = self.media_write_seq.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let rel_bin = rel_dir.join(format!("{key_hash}.bin"));
        let bin_final_path = self.cache_dir.join(&rel_bin);
        let meta_final_path = abs_dir.join(format!("{key_hash}.meta.json"));
        let bin_tmp_path = abs_dir.join(format!(".{key_hash}.{pid}.{seq}.bin.tmp"));
        let meta_tmp_path = abs_dir.join(format!(".{key_hash}.{pid}.{seq}.meta.tmp"));
        Ok(MediaWriteTarget {
            network: network.to_string(),
            id: id.to_string(),
            full_key,
            rel_bin_path: rel_bin.to_string_lossy().to_string(),
            bin_tmp_path,
            bin_final_path,
            meta_tmp_path,
            meta_final_path,
        })
    }

    /// Atomically commits a streamed `.bin.tmp` file + `.meta.json` pair under the SQLite
    /// lock, honoring HTTP 451 denial (`write_unless_denied`), bounded LRU pruning, and
    /// durable `content_dedup` indexing.
    pub fn commit_streamed_media(
        &self,
        target: &MediaWriteTarget,
        meta: &MediaDiskMeta,
    ) -> Result<MediaDiskRecord, CacheError> {
        let now = now_unix_secs();
        let new_size = meta.byte_length;
        let new_size_i64 = i64::try_from(new_size).unwrap_or(i64::MAX);
        let reader = public_reader();

        {
            let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
            let is_denied: Option<String> = conn
                .query_row(
                    "SELECT target_id FROM blocked_content WHERE target_id = ?1",
                    params![target.id],
                    |r| r.get(0),
                )
                .optional()?;
            if is_denied.is_some() {
                let _ = fs::remove_file(&target.bin_tmp_path);
                let _ = fs::remove_file(&target.meta_tmp_path);
                let _ = self.verified.verify_key_single_flight_write(
                    &reader,
                    0,
                    CacheEntryType::Media.verified_kind(),
                    true,
                    None,
                    1,
                );
                self.metrics
                    .moderation_blocked_451_total
                    .fetch_add(1, Ordering::Relaxed);
                return Err(CacheError::Blocked451(target.id.clone()));
            }

            let existing_size: Option<i64> = conn
                .query_row(
                    "SELECT size FROM cache_entries WHERE key = ?1",
                    params![target.full_key],
                    |r| r.get(0),
                )
                .optional()?;

            let meta_bytes = serde_json::to_vec(meta)
                .map_err(|e| CacheError::Io(std::io::Error::other(e.to_string())))?;
            fs::write(&target.meta_tmp_path, &meta_bytes)?;
            fs::rename(&target.bin_tmp_path, &target.bin_final_path)?;
            if let Err(err) = fs::rename(&target.meta_tmp_path, &target.meta_final_path) {
                let _ = fs::remove_file(&target.meta_tmp_path);
                return Err(CacheError::Io(err));
            }

            conn.execute(
                "INSERT INTO cache_entries(key, type, target_id, path, size, sha256, expires_at, created_at, last_accessed)
                 VALUES (?1, 'media', ?2, ?3, ?4, ?5, NULL, ?6, ?6)
                 ON CONFLICT(key) DO UPDATE SET
                   path = excluded.path,
                   size = excluded.size,
                   sha256 = excluded.sha256,
                   expires_at = NULL,
                   last_accessed = excluded.last_accessed",
                params![
                    target.full_key,
                    target.id,
                    target.rel_bin_path,
                    new_size_i64,
                    meta.sha256,
                    now
                ],
            )?;

            record_dedup_locked(
                &conn,
                &meta.sha256,
                &target.network,
                &target.id,
                &meta.mime,
                new_size_i64,
                now,
            );

            match existing_size {
                Some(old) => {
                    let old_u64 = u64::try_from(old).unwrap_or(0);
                    if new_size >= old_u64 {
                        self.tracked_bytes
                            .fetch_add(new_size - old_u64, Ordering::Relaxed);
                    } else {
                        self.sub_tracked(0, old_u64 - new_size);
                    }
                }
                None => {
                    self.tracked_entries.fetch_add(1, Ordering::Relaxed);
                    self.tracked_bytes.fetch_add(new_size, Ordering::Relaxed);
                }
            }

            self.prune_if_needed_locked(&conn, &target.full_key)?;
        }

        let units = i64::try_from((new_size / 1024).clamp(1, 90)).unwrap_or(1);
        let _ = self.verified.verify_key_single_flight_write(
            &reader,
            0,
            CacheEntryType::Media.verified_kind(),
            false,
            None,
            units,
        );
        self.metrics
            .media_streamed_total
            .fetch_add(1, Ordering::Relaxed);

        Ok(MediaDiskRecord {
            bin_path: target.bin_final_path.clone(),
            mime: meta.mime.clone(),
            byte_length: meta.byte_length,
            sha256: meta.sha256.clone(),
            filename: meta.filename.clone(),
        })
    }

    /// Reads persistent `.bin` + `.meta.json` media metadata without loading binary bytes into RAM.
    pub fn get_media_disk_entry(
        &self,
        network: &str,
        id: &str,
    ) -> Result<Option<MediaDiskRecord>, CacheError> {
        if self.is_blocked(id)?.is_some() {
            self.metrics
                .moderation_blocked_451_total
                .fetch_add(1, Ordering::Relaxed);
            return Err(CacheError::Blocked451(id.to_string()));
        }

        let full_key = format!("media:{network}:{id}");
        let rel_path: Option<String> = {
            let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
            conn.query_row(
                "SELECT path FROM cache_entries WHERE key = ?1",
                params![full_key],
                |r| r.get(0),
            )
            .optional()?
        };
        let Some(rel_bin) = rel_path else {
            return Ok(None);
        };
        let bin_path = self.cache_dir.join(&rel_bin);
        let meta_path = meta_path_for_bin(&bin_path);
        let Ok(meta_bytes) = fs::read(&meta_path) else {
            return Ok(None);
        };
        let Ok(meta) = serde_json::from_slice::<MediaDiskMeta>(&meta_bytes) else {
            return Ok(None);
        };
        if !is_sha256_hex(&meta.sha256) || meta.byte_length == 0 {
            return Ok(None);
        }
        let Ok(bin_stat) = fs::metadata(&bin_path) else {
            return Ok(None);
        };
        if !bin_stat.is_file() || bin_stat.len() != meta.byte_length {
            return Ok(None);
        }

        let now = now_unix_secs();
        if let Ok(conn) = self.conn.lock() {
            let _ = conn.execute(
                "UPDATE cache_entries SET last_accessed = ?1 WHERE key = ?2",
                params![now, full_key],
            );
            record_dedup_locked(
                &conn,
                &meta.sha256.to_ascii_lowercase(),
                network,
                id,
                &meta.mime,
                i64::try_from(meta.byte_length).unwrap_or(i64::MAX),
                now,
            );
        }
        self.metrics
            .cache_hits_total
            .fetch_add(1, Ordering::Relaxed);

        Ok(Some(MediaDiskRecord {
            bin_path,
            mime: meta.mime,
            byte_length: meta.byte_length,
            sha256: meta.sha256.to_ascii_lowercase(),
            filename: meta.filename,
        }))
    }

    pub fn has_media_on_disk(&self, network: &str, id: &str) -> bool {
        matches!(self.get_media_disk_entry(network, id), Ok(Some(_)))
    }

    pub fn lookup_dedup_entry(
        &self,
        sha256: &str,
        network: Option<&str>,
    ) -> Result<Option<ContentDedupEntry>, CacheError> {
        if !is_sha256_hex(sha256) {
            return Ok(None);
        }
        let normalized = sha256.to_ascii_lowercase();
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let found = conn
            .query_row(
                "SELECT d.sha256, d.network, d.tx_sig, d.mime, d.byte_length, d.indexed_at
                 FROM content_dedup d
                 WHERE d.sha256 = ?1
                   AND (?2 IS NULL OR d.network = ?2)
                   AND NOT EXISTS (SELECT 1 FROM blocked_content b WHERE b.target_id = d.tx_sig)
                 ORDER BY d.indexed_at ASC, d.network ASC
                 LIMIT 1",
                params![normalized, network],
                |r| {
                    Ok(ContentDedupEntry {
                        sha256: r.get(0)?,
                        network: r.get(1)?,
                        tx_sig: r.get(2)?,
                        mime: r.get(3)?,
                        byte_length: u64::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
                        indexed_at: r.get(5)?,
                    })
                },
            )
            .optional()?;
        if found.is_some() {
            self.metrics
                .media_dedup_hits_total
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(found)
    }

    /// Writes a verified chain row into `durable_row_index` (which is NEVER pruned
    /// by LRU cache eviction) and into the `rowid`-keyed FTS5 search catalog.
    pub fn record_durable_row(
        &self,
        record: &DurableRowRecord,
        title: &str,
        body: &str,
    ) -> Result<(), CacheError> {
        let now = now_unix_secs();
        {
            let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
            let denied_reason: Option<String> = conn
                .query_row(
                    "SELECT reason FROM blocked_content WHERE target_id = ?1 OR target_id = ?2 LIMIT 1",
                    params![record.tx_id, record.table_name],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(reason) = denied_reason {
                self.metrics
                    .moderation_blocked_451_total
                    .fetch_add(1, Ordering::Relaxed);
                return Err(CacheError::Blocked451(reason));
            }
            conn.execute(
                "INSERT INTO durable_row_index(network, dbroot, table_name, tx_id, signer, block_time, row_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(network, dbroot, table_name, tx_id) DO UPDATE SET
                   signer = excluded.signer,
                   block_time = excluded.block_time,
                   row_json = excluded.row_json",
                params![
                    record.network,
                    record.dbroot,
                    record.table_name,
                    record.tx_id,
                    record.signer,
                    record.block_time,
                    record.row_json
                ],
            )?;

            let catalog_id = format!(
                "{}:{}:{}:{}",
                record.network, record.dbroot, record.table_name, record.tx_id
            );
            conn.execute(
                "INSERT INTO catalog_entries(id, kind, network, title, body, tx_id, updated_at)
                 VALUES (?1, 'row', ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   title = excluded.title,
                   body = excluded.body,
                   updated_at = excluded.updated_at",
                params![catalog_id, record.network, title, body, record.tx_id, now],
            )?;
        }
        self.verified.record_durable_index_row();
        Ok(())
    }

    pub fn list_durable_rows(
        &self,
        network: &str,
        dbroot: &str,
        table_name: &str,
        limit: usize,
    ) -> Result<Vec<DurableRowRecord>, CacheError> {
        self.list_durable_rows_filtered(network, dbroot, table_name, None, None, limit)
    }

    pub fn list_durable_rows_filtered(
        &self,
        network: &str,
        dbroot: &str,
        table_name: &str,
        kind: Option<&str>,
        before: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DurableRowRecord>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let limit_i64 = i64::try_from(limit.min(10_000)).unwrap_or(100);
        let kind_filter = kind.map(str::trim).filter(|s| !s.is_empty());
        let before_sig = before.map(str::trim).filter(|s| !s.is_empty());

        let cursor_pos: Option<(i64, String)> = if let Some(sig) = before_sig {
            let found = conn
                .query_row(
                    "SELECT COALESCE(block_time, 0), tx_id
                     FROM durable_row_index
                     WHERE network = ?1 AND dbroot = ?2 AND table_name = ?3 AND tx_id = ?4
                     LIMIT 1",
                    params![network, dbroot, table_name, sig],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?;
            let Some(pos) = found else {
                return Ok(Vec::new());
            };
            Some(pos)
        } else {
            None
        };

        let mut out = Vec::new();
        if let Some((cursor_bt, cursor_tx)) = cursor_pos {
            let mut stmt = conn.prepare(
                "SELECT network, dbroot, table_name, tx_id, signer, block_time, row_json
                 FROM durable_row_index
                 WHERE network = ?1 AND dbroot = ?2 AND table_name = ?3
                   AND (?4 IS NULL OR json_extract(row_json, '$.kind') = ?4)
                   AND (
                       COALESCE(block_time, 0) < ?5
                       OR (COALESCE(block_time, 0) = ?5 AND tx_id < ?6)
                   )
                 ORDER BY COALESCE(block_time, 0) DESC, tx_id DESC
                 LIMIT ?7",
            )?;
            let rows = stmt.query_map(
                params![
                    network,
                    dbroot,
                    table_name,
                    kind_filter,
                    cursor_bt,
                    cursor_tx,
                    limit_i64
                ],
                durable_row_from_sql,
            )?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT network, dbroot, table_name, tx_id, signer, block_time, row_json
                 FROM durable_row_index
                 WHERE network = ?1 AND dbroot = ?2 AND table_name = ?3
                   AND (?4 IS NULL OR json_extract(row_json, '$.kind') = ?4)
                 ORDER BY COALESCE(block_time, 0) DESC, tx_id DESC
                 LIMIT ?5",
            )?;
            let rows = stmt.query_map(
                params![network, dbroot, table_name, kind_filter, limit_i64],
                durable_row_from_sql,
            )?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn get_durable_rows_by_tx_ids(
        &self,
        network: &str,
        dbroot: &str,
        table_name: &str,
        tx_ids: &[String],
    ) -> Result<Vec<DurableRowRecord>, CacheError> {
        if tx_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut bound: Vec<rusqlite::types::Value> = Vec::with_capacity(3 + tx_ids.len());
        bound.push(rusqlite::types::Value::Text(network.to_string()));
        bound.push(rusqlite::types::Value::Text(dbroot.to_string()));
        bound.push(rusqlite::types::Value::Text(table_name.to_string()));
        let mut placeholders = Vec::with_capacity(tx_ids.len());
        for tx_id in tx_ids {
            bound.push(rusqlite::types::Value::Text(tx_id.clone()));
            placeholders.push(format!("?{}", bound.len()));
        }
        let sql = format!(
            "SELECT network, dbroot, table_name, tx_id, signer, block_time, row_json
             FROM durable_row_index
             WHERE network = ?1 AND dbroot = ?2 AND table_name = ?3
               AND tx_id IN ({})
               AND NOT EXISTS (
                   SELECT 1 FROM blocked_content b
                   WHERE b.target_id = tx_id OR b.target_id = table_name
               )",
            placeholders.join(",")
        );
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut stmt = conn.prepare(&sql)?;
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            bound.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(params_refs.as_slice(), durable_row_from_sql)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn has_durable_row(
        &self,
        network: &str,
        dbroot: &str,
        table_name: &str,
        tx_id: &str,
    ) -> Result<bool, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM durable_row_index
                 WHERE network = ?1 AND dbroot = ?2 AND table_name = ?3 AND tx_id = ?4
                 LIMIT 1",
                params![network, dbroot, table_name, tx_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn list_solana_table_non_row_sigs(
        &self,
        table_pda: &str,
    ) -> Result<HashSet<String>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT tx_sig FROM solana_table_non_row_sigs
             WHERE table_pda = ?1
             ORDER BY recorded_at DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![table_pda, MAX_NON_ROW_SIGS_PER_TABLE], |r| {
            r.get::<_, String>(0)
        })?;
        let mut out = HashSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    pub fn record_solana_table_non_row_sigs(
        &self,
        table_pda: &str,
        sigs: &[String],
    ) -> Result<(), CacheError> {
        if sigs.is_empty() {
            return Ok(());
        }
        let now = now_unix_secs();
        let mut conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO solana_table_non_row_sigs(table_pda, tx_sig, recorded_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(table_pda, tx_sig) DO UPDATE SET recorded_at = excluded.recorded_at",
            )?;
            for sig in sigs {
                stmt.execute(params![table_pda, sig, now])?;
            }
        }
        tx.execute(
            "DELETE FROM solana_table_non_row_sigs
             WHERE table_pda = ?1
               AND tx_sig NOT IN (
                   SELECT tx_sig FROM solana_table_non_row_sigs
                   WHERE table_pda = ?1
                   ORDER BY recorded_at DESC, tx_sig DESC
                   LIMIT ?2
               )",
            params![table_pda, MAX_NON_ROW_SIGS_PER_TABLE],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_solana_table_sync_state(
        &self,
        table_pda: &str,
    ) -> Result<Option<(String, usize)>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let found = conn
            .query_row(
                "SELECT head_sig, scanned_limit FROM solana_table_sync_state WHERE table_pda = ?1",
                params![table_pda],
                |r| {
                    let sig: String = r.get(0)?;
                    let limit_raw: i64 = r.get(1)?;
                    Ok((sig, usize::try_from(limit_raw).unwrap_or(0)))
                },
            )
            .optional()?;
        Ok(found)
    }

    pub fn set_solana_table_sync_state(
        &self,
        table_pda: &str,
        head_sig: &str,
        scanned_limit: usize,
    ) -> Result<(), CacheError> {
        let now = now_unix_secs();
        let limit_i64 = i64::try_from(scanned_limit).unwrap_or(100);
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO solana_table_sync_state(table_pda, head_sig, scanned_limit, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(table_pda) DO UPDATE SET
               head_sig = excluded.head_sig,
               scanned_limit = excluded.scanned_limit,
               updated_at = excluded.updated_at",
            params![table_pda, head_sig, limit_i64, now],
        )?;
        Ok(())
    }

    pub fn get_evm_table_sync_state(
        &self,
        network: &str,
        dbroot: &str,
        table_name: &str,
    ) -> Result<Option<EvmTableSyncState>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let found = conn
            .query_row(
                "SELECT network, dbroot, table_name, synced_from_block, synced_to_block, complete
                 FROM evm_table_sync_state
                 WHERE network = ?1 AND dbroot = ?2 AND table_name = ?3",
                params![network, dbroot, table_name],
                |r| {
                    let from_raw: i64 = r.get(3)?;
                    let to_raw: i64 = r.get(4)?;
                    let complete_raw: i64 = r.get(5)?;
                    Ok(EvmTableSyncState {
                        network: r.get(0)?,
                        dbroot: r.get(1)?,
                        table_name: r.get(2)?,
                        synced_from_block: u64::try_from(from_raw).unwrap_or(0),
                        synced_to_block: u64::try_from(to_raw).unwrap_or(0),
                        complete: complete_raw != 0,
                    })
                },
            )
            .optional()?;
        Ok(found)
    }

    pub fn set_evm_table_sync_state(&self, state: &EvmTableSyncState) -> Result<(), CacheError> {
        let now = now_unix_secs();
        let from_i64 = i64::try_from(state.synced_from_block).unwrap_or(i64::MAX);
        let to_i64 = i64::try_from(state.synced_to_block).unwrap_or(i64::MAX);
        let complete_i64 = i64::from(state.complete);
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO evm_table_sync_state(network, dbroot, table_name, synced_from_block, synced_to_block, complete, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(network, dbroot, table_name) DO UPDATE SET
               synced_from_block = excluded.synced_from_block,
               synced_to_block = excluded.synced_to_block,
               complete = excluded.complete,
               updated_at = excluded.updated_at",
            params![
                state.network,
                state.dbroot,
                state.table_name,
                from_i64,
                to_i64,
                complete_i64,
                now,
            ],
        )?;
        Ok(())
    }

    /// Records a verified EVM transaction hash in the network-isolated signer index,
    /// keyed by `${network}:${addr_lower}` so Robinhood and BSC never cross-leak.
    pub fn record_evm_signer_tx(
        &self,
        network: &str,
        signer: &str,
        tx_hash: &str,
        block_number: Option<u64>,
        block_time: Option<i64>,
    ) -> Result<(), CacheError> {
        const MAX_SIGNER_TXS: i64 = 2_000;
        let trimmed_signer = signer.trim();
        let trimmed_hash = tx_hash.trim();
        if trimmed_signer.is_empty() || trimmed_hash.is_empty() {
            return Ok(());
        }
        let signer_lower = trimmed_signer.to_ascii_lowercase();
        let scope_key = evm_signer_scope_key(network, &signer_lower);
        let now = now_unix_secs();
        let block_num_i64 = block_number.map(|b| i64::try_from(b).unwrap_or(i64::MAX));

        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let is_denied: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM blocked_content WHERE target_id = ?1 LIMIT 1",
                params![trimmed_hash],
                |r| r.get(0),
            )
            .optional()?;
        if is_denied.is_some() {
            return Ok(());
        }
        conn.execute(
            "INSERT INTO evm_signer_index(scope_key, network, signer_lower, tx_hash, block_number, block_time, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(scope_key, tx_hash) DO UPDATE SET
               block_number = COALESCE(excluded.block_number, evm_signer_index.block_number),
               block_time = COALESCE(excluded.block_time, evm_signer_index.block_time),
               recorded_at = MAX(evm_signer_index.recorded_at, excluded.recorded_at)",
            params![
                scope_key,
                network,
                signer_lower,
                trimmed_hash,
                block_num_i64,
                block_time,
                now,
            ],
        )?;
        let _ = conn.execute(
            "DELETE FROM evm_signer_index
             WHERE scope_key = ?1
               AND tx_hash NOT IN (
                   SELECT tx_hash FROM evm_signer_index
                   WHERE scope_key = ?1
                   ORDER BY COALESCE(block_number, 0) DESC, recorded_at DESC, tx_hash DESC
                   LIMIT ?2
               )",
            params![scope_key, MAX_SIGNER_TXS],
        );
        Ok(())
    }

    pub fn list_evm_signer_tx_hashes(
        &self,
        network: &str,
        signer: &str,
        limit: usize,
    ) -> Result<Vec<String>, CacheError> {
        let scope_key = evm_signer_scope_key(network, signer);
        let limit_i64 = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT e.tx_hash
             FROM evm_signer_index e
             WHERE e.scope_key = ?1
               AND NOT EXISTS (SELECT 1 FROM blocked_content b WHERE b.target_id = e.tx_hash)
             ORDER BY COALESCE(e.block_number, 0) DESC, e.recorded_at DESC, e.tx_hash DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![scope_key, limit_i64], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_solana_signer_sigs(
        &self,
        signer: &str,
        limit: usize,
    ) -> Result<Vec<String>, CacheError> {
        let limit_i64 = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT tx_id
             FROM (
                 SELECT tx_id, COALESCE(block_time, 0) AS ord
                 FROM durable_row_index
                 WHERE network = 'solana' AND signer = ?1
                 UNION ALL
                 SELECT sig AS tx_id, COALESCE(block_time, slot, 0) AS ord
                 FROM ref_index
                 WHERE network = 'solana' AND writer = ?1
             ) t
             WHERE NOT EXISTS (SELECT 1 FROM blocked_content b WHERE b.target_id = t.tx_id)
             ORDER BY ord DESC, tx_id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![signer, limit_i64], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn record_sig_slot(
        &self,
        sig: &str,
        slot: u64,
        block_time: Option<i64>,
    ) -> Result<(), CacheError> {
        let now = now_unix_secs();
        let slot_i64 = i64::try_from(slot).unwrap_or(i64::MAX);
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO sig_slots(sig, slot, block_time, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(sig) DO UPDATE SET
               slot = excluded.slot,
               block_time = COALESCE(excluded.block_time, sig_slots.block_time),
               updated_at = excluded.updated_at",
            params![sig, slot_i64, block_time, now],
        )?;
        Ok(())
    }

    pub fn get_sig_slot(&self, sig: &str) -> Result<Option<u64>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let slot: Option<i64> = conn
            .query_row(
                "SELECT slot FROM sig_slots WHERE sig = ?1",
                params![sig],
                |r| r.get(0),
            )
            .optional()?;
        Ok(slot.and_then(|s| u64::try_from(s).ok()))
    }

    pub fn record_ref_index_item(&self, item: &RefIndexRecord) -> Result<(), CacheError> {
        if self.is_blocked(&item.sig)?.is_some() {
            return Ok(());
        }
        let now = now_unix_secs();
        let slot_i64 = item.slot.map(|s| i64::try_from(s).unwrap_or(i64::MAX));
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        if let Some(s) = slot_i64 {
            let _ = conn.execute(
                "INSERT INTO sig_slots(sig, slot, block_time, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(sig) DO UPDATE SET
                   slot = excluded.slot,
                   block_time = COALESCE(excluded.block_time, sig_slots.block_time),
                   updated_at = excluded.updated_at",
                params![item.sig, s, item.block_time, now],
            );
        }
        conn.execute(
            "INSERT INTO ref_index(sig, network, writer, table_pda, ref_key, instruction, kind, slot, block_time, metadata_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(sig, network) DO UPDATE SET
               writer = COALESCE(excluded.writer, ref_index.writer),
               table_pda = COALESCE(excluded.table_pda, ref_index.table_pda),
               ref_key = COALESCE(excluded.ref_key, ref_index.ref_key),
               instruction = COALESCE(excluded.instruction, ref_index.instruction),
               kind = COALESCE(excluded.kind, ref_index.kind),
               slot = COALESCE(excluded.slot, ref_index.slot),
               block_time = COALESCE(excluded.block_time, ref_index.block_time),
               metadata_json = COALESCE(excluded.metadata_json, ref_index.metadata_json),
               updated_at = excluded.updated_at",
            params![
                item.sig,
                item.network,
                item.writer,
                item.table_pda,
                item.ref_key,
                item.instruction,
                item.kind,
                slot_i64,
                item.block_time,
                item.metadata_json,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn query_ref_index(
        &self,
        filter: &RefQueryFilter,
    ) -> Result<(Vec<RefIndexRecord>, Option<String>), CacheError> {
        let mut clauses: Vec<String> = vec![
            "NOT EXISTS (SELECT 1 FROM blocked_content b WHERE b.target_id = r.sig)".to_string(),
        ];
        let mut bound: Vec<rusqlite::types::Value> = Vec::new();

        let mut add_in_clause = |col: &str, vals: &[String]| {
            if vals.is_empty() {
                return;
            }
            let mut placeholders = Vec::with_capacity(vals.len());
            for v in vals {
                bound.push(rusqlite::types::Value::Text(v.clone()));
                placeholders.push(format!("?{}", bound.len()));
            }
            clauses.push(format!("r.{col} IN ({})", placeholders.join(",")));
        };

        add_in_clause("writer", &filter.writers);
        add_in_clause("table_pda", &filter.tables);
        add_in_clause("ref_key", &filter.ref_keys);
        add_in_clause("instruction", &filter.instructions);
        add_in_clause("kind", &filter.kinds);

        if let Some(min_slot) = filter.slot_min {
            bound.push(rusqlite::types::Value::Integer(
                i64::try_from(min_slot).unwrap_or(i64::MAX),
            ));
            clauses.push(format!("r.slot >= ?{}", bound.len()));
        }
        if let Some(max_slot) = filter.slot_max {
            bound.push(rusqlite::types::Value::Integer(
                i64::try_from(max_slot).unwrap_or(i64::MAX),
            ));
            clauses.push(format!("r.slot <= ?{}", bound.len()));
        }
        if let Some(min_bt) = filter.block_time_min {
            bound.push(rusqlite::types::Value::Integer(min_bt));
            clauses.push(format!("r.block_time >= ?{}", bound.len()));
        }
        if let Some(max_bt) = filter.block_time_max {
            bound.push(rusqlite::types::Value::Integer(max_bt));
            clauses.push(format!("r.block_time <= ?{}", bound.len()));
        }

        let order = if filter.sort_asc {
            "ORDER BY COALESCE(r.slot, 0) ASC, r.sig ASC"
        } else {
            "ORDER BY COALESCE(r.slot, 0) DESC, r.sig DESC"
        };
        let limit = filter.limit.clamp(1, 200);
        let fetch_limit = i64::try_from(limit + 1).unwrap_or(201);
        let offset_i64 = i64::try_from(filter.offset).unwrap_or(0);
        bound.push(rusqlite::types::Value::Integer(fetch_limit));
        let limit_idx = bound.len();
        bound.push(rusqlite::types::Value::Integer(offset_i64));
        let offset_idx = bound.len();

        let sql = format!(
            "SELECT r.sig, r.network, r.writer, r.table_pda, r.ref_key, r.instruction, r.kind, r.slot, r.block_time, r.metadata_json
             FROM ref_index r
             WHERE {}
             {order}
             LIMIT ?{limit_idx} OFFSET ?{offset_idx}",
            clauses.join(" AND ")
        );

        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut stmt = conn.prepare(&sql)?;
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            bound.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(params_refs.as_slice(), |r| {
            let slot_raw: Option<i64> = r.get(7)?;
            let metadata_raw: Option<String> = r.get(9)?;
            Ok(RefIndexRecord {
                sig: r.get(0)?,
                network: r.get(1)?,
                writer: r.get(2)?,
                table_pda: r.get(3)?,
                ref_key: r.get(4)?,
                instruction: r.get(5)?,
                kind: r.get(6)?,
                slot: slot_raw.and_then(|s| u64::try_from(s).ok()),
                block_time: r.get(8)?,
                metadata_json: if filter.include_metadata {
                    metadata_raw
                } else {
                    None
                },
            })
        })?;

        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            Some((filter.offset + limit).to_string())
        } else {
            None
        };
        Ok((items, next_cursor))
    }

    pub fn get_ref_index_metadata(
        &self,
        sig: &str,
        network: &str,
    ) -> Result<Option<String>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let meta: Option<Option<String>> = conn
            .query_row(
                "SELECT metadata_json FROM ref_index WHERE sig = ?1 AND network = ?2",
                params![sig, network],
                |r| r.get(0),
            )
            .optional()?;
        Ok(meta.flatten().filter(|s| !s.is_empty()))
    }

    pub fn record_session_chunk(&self, rec: &SessionChunkRecord) -> Result<bool, CacheError> {
        let (stored, _blocked) =
            self.record_session_chunks_batch(std::slice::from_ref(rec), false)?;
        Ok(stored > 0)
    }

    /// Atomically persists a batch of verified `post_chunk` payloads inside one SQLite transaction,
    /// honoring HTTP 451 moderation and optionally populating `sig_slots` + `ref_index` for R2 backfill.
    /// Returns `(stored_count, skipped_blocked_451_count)`.
    pub fn record_session_chunks_batch(
        &self,
        records: &[SessionChunkRecord],
        index_refs: bool,
    ) -> Result<(usize, usize), CacheError> {
        if records.is_empty() {
            return Ok((0, 0));
        }
        let now = now_unix_secs();
        let mut conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stored = 0usize;
        let mut skipped_blocked = 0usize;

        {
            let mut blocked_stmt = tx.prepare_cached(
                "SELECT 1 FROM blocked_content WHERE target_id = ?1 OR target_id = ?2 LIMIT 1",
            )?;
            let mut chunk_stmt = tx.prepare_cached(
                "INSERT INTO session_chunks(session_pda, writer, chunk_index, chunk_text, tx_sig, slot, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(session_pda, writer, chunk_index) DO UPDATE SET
                   chunk_text = excluded.chunk_text,
                   tx_sig = excluded.tx_sig,
                   slot = COALESCE(excluded.slot, session_chunks.slot),
                   updated_at = excluded.updated_at",
            )?;
            let mut slot_stmt = tx.prepare_cached(
                "INSERT INTO sig_slots(sig, slot, block_time, updated_at)
                 VALUES (?1, ?2, NULL, ?3)
                 ON CONFLICT(sig) DO UPDATE SET
                   slot = excluded.slot,
                   updated_at = excluded.updated_at",
            )?;
            let mut ref_stmt = tx.prepare_cached(
                "INSERT INTO ref_index(sig, network, writer, table_pda, ref_key, instruction, kind, slot, block_time, metadata_json, updated_at)
                 VALUES (?1, 'solana', ?2, ?3, ?4, 'post_chunk', 'chunk', ?5, NULL, NULL, ?6)
                 ON CONFLICT(sig, network) DO UPDATE SET
                   writer = COALESCE(excluded.writer, ref_index.writer),
                   table_pda = COALESCE(excluded.table_pda, ref_index.table_pda),
                   ref_key = COALESCE(excluded.ref_key, ref_index.ref_key),
                   slot = COALESCE(excluded.slot, ref_index.slot),
                   updated_at = excluded.updated_at",
            )?;

            for rec in records {
                let is_blocked: Option<i64> = blocked_stmt
                    .query_row(params![rec.tx_sig, rec.session_pda], |r| r.get(0))
                    .optional()?;
                if is_blocked.is_some() {
                    skipped_blocked += 1;
                    continue;
                }
                let slot_i64 = rec.slot.map(|s| i64::try_from(s).unwrap_or(i64::MAX));
                chunk_stmt.execute(params![
                    rec.session_pda,
                    rec.writer,
                    i64::from(rec.chunk_index),
                    rec.chunk_text,
                    rec.tx_sig,
                    slot_i64,
                    now,
                ])?;
                if index_refs {
                    if let Some(s) = slot_i64 {
                        slot_stmt.execute(params![rec.tx_sig, s, now])?;
                    }
                    let idx_key = format!("chunk:{}", rec.chunk_index);
                    ref_stmt.execute(params![
                        rec.tx_sig,
                        rec.writer,
                        rec.session_pda,
                        idx_key,
                        slot_i64,
                        now,
                    ])?;
                }
                stored += 1;
            }
        }

        tx.commit()?;
        Ok((stored, skipped_blocked))
    }

    pub fn present_session_chunk_indices(
        &self,
        session_pda: &str,
        writer: &str,
        total_chunks: Option<usize>,
    ) -> Result<HashSet<u32>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut present = HashSet::new();
        if let Some(total) = total_chunks {
            let total_i64 = i64::try_from(total).unwrap_or(i64::MAX);
            let mut stmt = conn.prepare_cached(
                "SELECT chunk_index FROM session_chunks
                 WHERE session_pda = ?1 AND writer = ?2 AND chunk_index >= 0 AND chunk_index < ?3",
            )?;
            let rows = stmt.query_map(params![session_pda, writer, total_i64], |r| {
                r.get::<_, i64>(0)
            })?;
            for row in rows {
                if let Ok(idx) = u32::try_from(row?) {
                    present.insert(idx);
                }
            }
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT chunk_index FROM session_chunks
                 WHERE session_pda = ?1 AND writer = ?2 AND chunk_index >= 0",
            )?;
            let rows = stmt.query_map(params![session_pda, writer], |r| r.get::<_, i64>(0))?;
            for row in rows {
                if let Ok(idx) = u32::try_from(row?) {
                    present.insert(idx);
                }
            }
        }
        Ok(present)
    }

    pub fn present_session_chunk_sigs(
        &self,
        session_pda: &str,
        writer: &str,
    ) -> Result<HashSet<String>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut sigs = HashSet::new();
        let mut stmt = conn.prepare_cached(
            "SELECT tx_sig FROM session_chunks
             WHERE session_pda = ?1 AND writer = ?2 AND tx_sig IS NOT NULL AND tx_sig != ''",
        )?;
        let rows = stmt.query_map(params![session_pda, writer], |r| r.get::<_, String>(0))?;
        for row in rows {
            sigs.insert(row?);
        }
        Ok(sigs)
    }

    pub fn read_session_chunk(
        &self,
        session_pda: &str,
        writer: &str,
        chunk_index: u32,
    ) -> Result<Option<String>, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        conn.query_row(
            "SELECT chunk_text FROM session_chunks
             WHERE session_pda = ?1 AND writer = ?2 AND chunk_index = ?3",
            params![session_pda, writer, i64::from(chunk_index)],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn ref_index_stats(&self) -> Result<RefQueryStats, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let total_items: i64 =
            conn.query_row("SELECT COUNT(*) FROM ref_index", [], |r| r.get(0))?;
        let sig_slots_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM sig_slots", [], |r| r.get(0))?;
        let distinct_writers: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT writer) FROM ref_index WHERE writer IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        let distinct_tables: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT table_pda) FROM ref_index WHERE table_pda IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
        Ok(RefQueryStats {
            total_items: u64::try_from(total_items).unwrap_or(0),
            sig_slots_count: u64::try_from(sig_slots_count).unwrap_or(0),
            distinct_writers: u64::try_from(distinct_writers).unwrap_or(0),
            distinct_tables: u64::try_from(distinct_tables).unwrap_or(0),
        })
    }

    pub fn index_catalog_entry(
        &self,
        id: &str,
        kind: &str,
        network: &str,
        title: &str,
        body: &str,
        tx_id: &str,
    ) -> Result<(), CacheError> {
        let now = now_unix_secs();
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        conn.execute(
            "INSERT INTO catalog_entries(id, kind, network, title, body, tx_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               kind = excluded.kind,
               network = excluded.network,
               title = excluded.title,
               body = excluded.body,
               tx_id = excluded.tx_id,
               updated_at = excluded.updated_at",
            params![id, kind, network, title, body, tx_id, now],
        )?;
        Ok(())
    }

    /// Searches the `rowid`-keyed FTS5 catalog with strict query length (`<= 256`)
    /// and token count (`<= 16`) caps. All tokens are safely double-quoted so raw
    /// FTS5 operators cannot trigger query syntax errors or injection.
    pub fn search_catalog(
        &self,
        raw_query: &str,
        kind: Option<&str>,
        network: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SearchHit>, CacheError> {
        if raw_query.len() > MAX_SEARCH_QUERY_CHARS {
            return Err(CacheError::InvalidQuery(format!(
                "query exceeds max length of {MAX_SEARCH_QUERY_CHARS} chars"
            )));
        }
        let trimmed = raw_query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() > MAX_SEARCH_TOKENS {
            return Err(CacheError::InvalidQuery(format!(
                "query exceeds max token count of {MAX_SEARCH_TOKENS}"
            )));
        }
        let match_expr = tokens
            .iter()
            .map(|tok| format!("\"{}\"*", tok.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" ");

        let clamped_limit = i64::try_from(limit.clamp(1, 100)).unwrap_or(20);
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT c.id, c.kind, c.network, c.title, c.body, c.tx_id, c.updated_at
             FROM catalog_entries c
             JOIN catalog_fts f ON f.rowid = c.rowid
             WHERE catalog_fts MATCH ?1
               AND (?2 IS NULL OR c.kind = ?2)
               AND (?3 IS NULL OR c.network = ?3)
             ORDER BY bm25(catalog_fts), c.updated_at DESC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(params![match_expr, kind, network, clamped_limit], |r| {
            Ok(SearchHit {
                id: r.get(0)?,
                kind: r.get(1)?,
                network: r.get(2)?,
                title: r.get(3)?,
                body: r.get(4)?,
                tx_id: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn build_manifest(&self) -> Result<CacheManifest, CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        let mut stmt = conn.prepare(
            "SELECT key, type, size, sha256, created_at, last_accessed
             FROM cache_entries
             ORDER BY key ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ManifestEntry {
                key: r.get(0)?,
                entry_type: r.get(1)?,
                size: u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                sha256: r.get(3)?,
                created_at: r.get(4)?,
                last_accessed: r.get(5)?,
            })
        })?;
        let mut entries = Vec::new();
        let mut total_bytes = 0_u64;
        for row in rows {
            let item = row?;
            total_bytes = total_bytes.saturating_add(item.size);
            entries.push(item);
        }
        Ok(CacheManifest {
            version: 2,
            generated_at: now_unix_secs(),
            total_entries: u64::try_from(entries.len()).unwrap_or(0),
            total_bytes,
            entries,
        })
    }

    /// Authenticated, single-flight, WAL-safe snapshot in pure Rust:
    /// - Enforces single active snapshot via `VerifiedControllers::try_begin_snapshot`.
    /// - Exports SQLite exclusively through `VACUUM INTO` with `busy_timeout >= 5000ms`
    ///   (ZERO `sh -c` and ZERO unsafe raw WAL copy fallback).
    /// - Packs `cache.db` + blob subdirectories via `tar::Builder` + `flate2::write::GzEncoder`.
    /// - Uses `tempfile::tempdir()` so staging cleanup is guaranteed on every exit path.
    pub fn create_wal_safe_snapshot(
        &self,
        admin: &AdminOperatorSender,
    ) -> Result<Vec<u8>, CacheError> {
        self.verified
            .try_begin_snapshot(admin, VACUUM_BUSY_TIMEOUT_MS)
            .map_err(|_| CacheError::SnapshotConflict)?;

        let stage_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                let _ = self.verified.abort_snapshot_vacuum_failure(admin);
                self.metrics
                    .snapshots_failed_total
                    .fetch_add(1, Ordering::Relaxed);
                return Err(CacheError::Io(err));
            }
        };

        let staged_db = stage_dir.path().join("cache.db");
        let vacuum_result = self.vacuum_db_into(&staged_db);
        if let Err(err) = vacuum_result {
            let _ = self.verified.abort_snapshot_vacuum_failure(admin);
            self.metrics
                .snapshots_failed_total
                .fetch_add(1, Ordering::Relaxed);
            return Err(CacheError::SnapshotFailed(err.to_string()));
        }

        if let Err(msg) = self.verified.mark_snapshot_streaming(admin) {
            let _ = self.verified.abort_snapshot_vacuum_failure(admin);
            self.metrics
                .snapshots_failed_total
                .fetch_add(1, Ordering::Relaxed);
            return Err(CacheError::SnapshotFailed(msg.to_string()));
        }

        let tar_result = pack_snapshot_tar_gz(&staged_db, &self.cache_dir);
        let _ = self.verified.complete_snapshot(admin);

        match tar_result {
            Ok(archive) => {
                self.metrics
                    .snapshots_completed_total
                    .fetch_add(1, Ordering::Relaxed);
                Ok(archive)
            }
            Err(err) => {
                self.metrics
                    .snapshots_failed_total
                    .fetch_add(1, Ordering::Relaxed);
                Err(CacheError::Io(err))
            }
        }
    }

    fn vacuum_db_into(&self, target_db: &Path) -> Result<(), CacheError> {
        let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
        conn.busy_timeout(Duration::from_millis(
            u64::try_from(VACUUM_BUSY_TIMEOUT_MS).unwrap_or(5_000),
        ))?;
        let target_str = target_db.to_string_lossy().to_string();
        conn.execute("VACUUM INTO ?1", params![target_str])?;
        Ok(())
    }

    fn delete_entry_internal(
        &self,
        full_key: &str,
        rel_path: &str,
        size: i64,
    ) -> Result<(), CacheError> {
        {
            let conn = self.conn.lock().map_err(|_| CacheError::LockPoisoned)?;
            conn.execute(
                "DELETE FROM cache_entries WHERE key = ?1",
                params![full_key],
            )?;
        }
        remove_cache_file_and_meta(&self.cache_dir, rel_path);
        self.sub_tracked(1, u64::try_from(size).unwrap_or(0));
        Ok(())
    }

    fn prune_if_needed_locked(
        &self,
        conn: &Connection,
        protected_key: &str,
    ) -> Result<(), CacheError> {
        let current = self.tracked_bytes.load(Ordering::Relaxed);
        if current <= self.max_bytes {
            return Ok(());
        }
        let target_watermark = (self.max_bytes.saturating_mul(9)) / 10;
        let mut to_evict: Vec<(String, String, i64)> = Vec::new();
        let mut projected = current;

        {
            let mut stmt = conn.prepare(
                "SELECT key, path, size FROM cache_entries
                 WHERE key != ?1
                 ORDER BY last_accessed ASC",
            )?;
            let rows = stmt.query_map(params![protected_key], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                if projected <= target_watermark {
                    break;
                }
                let (k, p, sz) = row?;
                let sz_u64 = u64::try_from(sz).unwrap_or(0);
                projected = projected.saturating_sub(sz_u64);
                to_evict.push((k, p, sz));
            }
        }

        let mut evicted_bytes = 0_u64;
        let evicted_count = u64::try_from(to_evict.len()).unwrap_or(0);
        for (k, rel_path, sz) in to_evict {
            conn.execute("DELETE FROM cache_entries WHERE key = ?1", params![k])?;
            remove_cache_file_and_meta(&self.cache_dir, &rel_path);
            evicted_bytes = evicted_bytes.saturating_add(u64::try_from(sz).unwrap_or(0));
            if let Ok(mut mem) = self.mem.lock() {
                mem.remove(&k);
            }
        }
        self.sub_tracked(evicted_count, evicted_bytes);
        Ok(())
    }

    fn sub_tracked(&self, count: u64, bytes: u64) {
        fn saturating_sub_atomic(atom: &AtomicU64, delta: u64) {
            if delta == 0 {
                return;
            }
            let mut cur = atom.load(Ordering::Relaxed);
            while atom
                .compare_exchange_weak(
                    cur,
                    cur.saturating_sub(delta),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_err()
            {
                cur = atom.load(Ordering::Relaxed);
            }
        }
        saturating_sub_atomic(&self.tracked_entries, count);
        saturating_sub_atomic(&self.tracked_bytes, bytes);
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }
}

fn pack_snapshot_tar_gz(staged_db: &Path, cache_dir: &Path) -> Result<Vec<u8>, std::io::Error> {
    let mut compressed = Vec::new();
    {
        let encoder = GzEncoder::new(&mut compressed, Compression::default());
        let mut tar = tar::Builder::new(encoder);

        tar.append_path_with_name(staged_db, "cache.db")?;

        for entry in fs::read_dir(cache_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if matches!(
                name_str.as_ref(),
                "cache.db" | "cache.db-wal" | "cache.db-shm" | "backups"
            ) {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                tar.append_dir_all(name_str.as_ref(), &path)?;
            } else if path.is_file() {
                tar.append_path_with_name(&path, name_str.as_ref())?;
            }
        }

        let mut encoder = tar.into_inner()?;
        encoder.flush()?;
        let _ = encoder.finish()?;
    }
    Ok(compressed)
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

/// Automatically and atomically migrates legacy single-column `sha256 TEXT PRIMARY KEY`
/// `content_dedup` SQLite tables to composite `PRIMARY KEY (sha256, network)` without data loss.
fn migrate_content_dedup_if_legacy(conn: &mut Connection) -> Result<(), CacheError> {
    let mut pk_cols: Vec<(String, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(content_dedup)")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
        })?;
        for row in rows {
            let (name, pk) = row?;
            if pk > 0 {
                pk_cols.push((name, pk));
            }
        }
    }

    pk_cols.sort_by_key(|(_, pk)| *pk);
    let already_composite = pk_cols.len() == 2
        && pk_cols[0].0.eq_ignore_ascii_case("sha256")
        && pk_cols[0].1 == 1
        && pk_cols[1].0.eq_ignore_ascii_case("network")
        && pk_cols[1].1 == 2;
    if already_composite || pk_cols.is_empty() {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "
        DROP TABLE IF EXISTS content_dedup_v2;
        CREATE TABLE content_dedup_v2 (
            sha256 TEXT NOT NULL,
            network TEXT NOT NULL,
            tx_sig TEXT NOT NULL,
            mime TEXT NOT NULL,
            byte_length INTEGER NOT NULL,
            indexed_at INTEGER NOT NULL,
            PRIMARY KEY (sha256, network)
        );
        INSERT OR IGNORE INTO content_dedup_v2(sha256, network, tx_sig, mime, byte_length, indexed_at)
            SELECT LOWER(sha256), network, tx_sig, mime, byte_length, indexed_at
            FROM content_dedup
            WHERE sha256 IS NOT NULL AND network IS NOT NULL;
        DROP TABLE content_dedup;
        ALTER TABLE content_dedup_v2 RENAME TO content_dedup;
        CREATE INDEX IF NOT EXISTS idx_content_dedup_network
            ON content_dedup(network);
        CREATE INDEX IF NOT EXISTS idx_content_dedup_tx_sig
            ON content_dedup(tx_sig);
        ",
    )?;
    tx.commit()?;
    Ok(())
}

fn record_dedup_locked(
    conn: &Connection,
    sha256: &str,
    network: &str,
    tx_sig: &str,
    mime: &str,
    byte_length: i64,
    indexed_at: i64,
) {
    let normalized = sha256.to_ascii_lowercase();
    let _ = conn.execute(
        "INSERT OR IGNORE INTO content_dedup(sha256, network, tx_sig, mime, byte_length, indexed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![normalized, network, tx_sig, mime, byte_length, indexed_at],
    );
}

fn cache_key_hash(full_key: &str) -> String {
    let hex_digest = hex::encode(Sha256::digest(full_key.as_bytes()));
    hex_digest[..24].to_string()
}

fn meta_path_for_bin(bin_path: &Path) -> PathBuf {
    let mut s = bin_path.to_string_lossy().to_string();
    if let Some(stem) = s.strip_suffix(".bin") {
        s = format!("{stem}.meta.json");
    } else {
        s.push_str(".meta.json");
    }
    PathBuf::from(s)
}

fn durable_row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<DurableRowRecord> {
    Ok(DurableRowRecord {
        network: r.get(0)?,
        dbroot: r.get(1)?,
        table_name: r.get(2)?,
        tx_id: r.get(3)?,
        signer: r.get(4)?,
        block_time: r.get(5)?,
        row_json: r.get(6)?,
    })
}

fn remove_cache_file_and_meta(cache_dir: &Path, rel_path: &str) {
    let full_path = cache_dir.join(rel_path);
    let _ = fs::remove_file(&full_path);
    if rel_path.ends_with(".bin") {
        let _ = fs::remove_file(meta_path_for_bin(&full_path));
    }
}
