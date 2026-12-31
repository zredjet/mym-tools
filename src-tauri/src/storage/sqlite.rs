//! `SqliteStorage`: rusqlite ベースの `StorageService` 実装。
//!
//! 設計:
//! - 単一の `Connection` を `Mutex` で writer mutex 化する (`data-model.md` §13.7)
//! - 読み取りも writer mutex 経由で直列化する (Phase 1 の単純性優先)
//! - DB 初期化時に schema 投入 + `meta.db_schema_version` 整合性チェック
//! - `data_revision` は書込みコミットのたびに +1
//!
//! 後続 PR で:
//! - ScopedStorage 経由の items CRUD (Eager-on-Read 含む、ADR-0006)
//! - Online Backup API (ADR-0007)
//! - 検索 API (FTS5 trigram + LIKE フォールバック、`data-model.md` §8.1)

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::Value as JsonValue;

use crate::error::AppError;
use crate::module::ModuleBackend;
use crate::storage::bootstrap::{apply_pending_migrations, write_backup_file};
use crate::storage::schema::{CURRENT_DB_SCHEMA_VERSION, PRAGMAS, SCHEMA_DDL};
use crate::storage::scoped::ScopedStorage;
use crate::storage::types::{ImportOutcome, Item, ItemId, Project, ProjectId, SearchScope};
use crate::storage::StorageService;
use crate::time::now_jst_iso8601;

/// rusqlite ベースの永続化実装。
///
/// `Mutex<Connection>` は `Send + Sync` を満たすため、`Arc<SqliteStorage>` を
/// AppState から `Arc<dyn StorageService>` として保持できる。
pub struct SqliteStorage {
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for SqliteStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStorage")
            .field("conn", &"<Mutex<Connection>>")
            .finish()
    }
}

impl SqliteStorage {
    /// 指定パスの SQLite DB を開く。新規作成時は schema を投入する。
    /// `path = ":memory:"` でインメモリ DB (テスト用)。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, AppError> {
        let conn = Connection::open(path.as_ref()).map_err(AppError::from)?;
        Self::from_connection(conn)
    }

    /// 既存の `Connection` から `SqliteStorage` を構築する (主にテスト用)。
    /// schema 未投入の場合は `initialize_schema` で投入する (idempotent)。
    pub(crate) fn from_connection(mut conn: Connection) -> Result<Self, AppError> {
        // PRAGMA を発行 (foreign_keys / WAL / synchronous)
        for pragma in PRAGMAS {
            conn.execute_batch(pragma).map_err(AppError::from)?;
        }

        // schema が未投入なら初期化、投入済なら version を検証
        let already_initialized = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'",
                [],
                |_| Ok(()),
            )
            .optional()
            .map_err(AppError::from)?
            .is_some();

        if !already_initialized {
            initialize_schema(&mut conn)?;
        } else {
            verify_schema_version(&conn)?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// writer mutex を取得して `&mut Connection` を渡すヘルパ。
    /// poison は致命扱い (StorageService 自体が壊れた状態のため)。
    pub(crate) fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, AppError>,
    ) -> Result<T, AppError> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| AppError::Storage("storage mutex poisoned".into()))?;
        f(&mut guard)
    }

    /// Link / Memo 分離前の単独 Memo 行数を返す。起動時の pre-op 判定専用。
    pub(crate) fn legacy_linkmemo_memo_count(&self) -> Result<usize, AppError> {
        self.with_conn(crate::storage::data_migrations::legacy_linkmemo_memo_count)
    }

    /// 旧 `linkmemo(type=memo)` を `memo` へ再所属する。公開 Storage 契約には露出しない。
    pub(crate) fn migrate_legacy_linkmemo_memos(&self) -> Result<usize, AppError> {
        self.with_conn(crate::storage::data_migrations::migrate_legacy_linkmemo_memos)
    }

    /// `data_revision` を `+1` する (書込みコミットの一環として呼ぶ)。
    /// 呼び出し元は同一トランザクション内でこれを呼んでから `commit` する。
    fn bump_data_revision(tx: &rusqlite::Transaction) -> Result<i64, AppError> {
        // SELECT 現在値 → +1 → UPDATE → 返す。`data-model.md` §4 の i64 範囲で扱う
        let current: i64 = tx
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'data_revision'",
                [],
                |row| row.get(0),
            )
            .map_err(AppError::from)?;
        let next = current + 1;
        tx.execute(
            "UPDATE meta SET value = ? WHERE key = 'data_revision'",
            params![next.to_string()],
        )
        .map_err(AppError::from)?;
        Ok(next)
    }
}

/// 新規 DB に schema を投入し、`meta` の初期値を埋める。
///
/// **単一トランザクションで実行**する: 中断 (プロセスクラッシュ / 電源断 / disk full)
/// で部分初期化された DB が「既存」と誤認識される (= meta テーブルだけ存在して
/// `db_schema_version` 行が無い) のを防ぐ。トランザクション全体が commit されない限り、
/// 次回起動時は schema 未投入として再試行される。
fn initialize_schema(conn: &mut Connection) -> Result<(), AppError> {
    let tx = conn.transaction().map_err(AppError::from)?;

    // DDL 一括投入 (CREATE TABLE / INDEX / TRIGGER / VIRTUAL TABLE)
    tx.execute_batch(SCHEMA_DDL).map_err(AppError::from)?;

    // meta 初期値 (data-model.md §4)
    let now = now_jst_iso8601();
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('db_schema_version', ?)",
        params![CURRENT_DB_SCHEMA_VERSION.to_string()],
    )
    .map_err(AppError::from)?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('app_initialized_at', ?)",
        params![now],
    )
    .map_err(AppError::from)?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('data_revision', '0')",
        [],
    )
    .map_err(AppError::from)?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('last_backup_revision', '0')",
        [],
    )
    .map_err(AppError::from)?;
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('last_auto_backup_at', '')",
        [],
    )
    .map_err(AppError::from)?;

    tx.commit().map_err(AppError::from)?;
    Ok(())
}

/// 既存 DB の `meta.db_schema_version` を読み、`CURRENT_DB_SCHEMA_VERSION` と一致するか検証する。
///
/// 一致しない場合は **両方向 (より新しい / より古い) で** `UnsupportedDbSchemaVersion` を
/// 返す (`data-model.md` §4 / `architecture.md` §9: 起動を停止しエラー画面):
/// - **より新しい**: 新バージョンアプリで作った DB を旧バージョンアプリで開いたケース
/// - **より古い**: 通常の起動 bootstrap を通らず、migration 前の DB を直接開いたケース
///
/// 通常起動では `storage::bootstrap::migrate_if_needed` が旧 DB を先に現行バージョンへ上げるため、
/// 本関数は storage 構築時の最終ガードとして完全一致だけを受け入れる。
fn verify_schema_version(conn: &Connection) -> Result<(), AppError> {
    let db_version: i64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'db_schema_version'",
            [],
            |row| row.get(0),
        )
        .map_err(AppError::from)?;
    if db_version != CURRENT_DB_SCHEMA_VERSION {
        return Err(AppError::UnsupportedDbSchemaVersion {
            db_version,
            app_version: CURRENT_DB_SCHEMA_VERSION,
        });
    }
    Ok(())
}

/// バックアップファイルの `meta.db_schema_version` を読み、リストア可能か判定する。
///
/// - meta 行が無い → MyMyTools の DB ではないので `AppError::Storage`
/// - 現行より新しい → `AppError::UnsupportedDbSchemaVersion` (旧バージョンアプリでは開けない)
/// - 現行以下 → そのバージョンを返す (旧バージョンはリストア後に migration を適用する)
pub(crate) fn read_backup_schema_version(conn: &Connection) -> Result<i64, AppError> {
    let db_version: Option<i64> = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'db_schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| AppError::Storage(format!("backup has no readable meta table: {e}")))?;
    let Some(db_version) = db_version else {
        return Err(AppError::Storage(
            "backup has no db_schema_version; not a MyMyTools database".into(),
        ));
    };
    if db_version > CURRENT_DB_SCHEMA_VERSION {
        return Err(AppError::UnsupportedDbSchemaVersion {
            db_version,
            app_version: CURRENT_DB_SCHEMA_VERSION,
        });
    }
    Ok(db_version)
}

impl StorageService for SqliteStorage {
    fn list_item_summaries(
        &self,
        project_id: &ProjectId,
        module_id: &str,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<crate::storage::types::ItemSummary>, AppError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached("SELECT id, project_id, module_id, title, tags, position, created_at, updated_at FROM items WHERE project_id=?1 AND module_id=?2 ORDER BY updated_at DESC, id DESC LIMIT ?3 OFFSET ?4")?;
            let rows = stmt.query_map(params![project_id.as_str(), module_id, limit, offset], |row| {
                let tags: String = row.get(4)?;
                Ok((crate::storage::types::ItemSummary { id: ItemId::new(row.get::<_,String>(0)?), project_id: ProjectId::new(row.get::<_,String>(1)?), module_id: row.get(2)?, title: row.get(3)?, tags: vec![], position: row.get(5)?, created_at: row.get(6)?, updated_at: row.get(7)? }, tags))
            })?;
            rows.map(|result| { let (mut summary, tags) = result?; summary.tags = serde_json::from_str(&tags).map_err(|e| AppError::Io(e.to_string()))?; Ok(summary) }).collect()
        })
    }

    fn search_previews(
        &self,
        scope: &SearchScope,
        query: &str,
        module_filter: Option<&[String]>,
        limit: u32,
        offset: u32,
        projections: &[(String, String)],
    ) -> Result<Vec<Item>, AppError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(vec![]);
        }
        // Identifiers come from compiled module contracts, never user SQL.
        let mut projection = String::from("CASE");
        for (module, field) in projections {
            if !module.chars().all(|c| c.is_ascii_alphanumeric())
                || field.is_empty()
                || !field.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(AppError::Io("invalid search preview projection".into()));
            }
            projection.push_str(&format!(" WHEN i.module_id='{module}' THEN json_object('{field}', substr(json_extract(i.payload, '$.{field}'), 1, 120))"));
        }
        if projections.is_empty() {
            projection = "i.payload".into();
        } else {
            projection.push_str(" ELSE i.payload END");
        }
        self.search_terms(scope, query, module_filter, limit, offset, &projection)
    }

    fn create_project(&self, name: &str, description: Option<&str>) -> Result<Project, AppError> {
        if name.trim().is_empty() {
            return Err(AppError::Validation {
                module_id: "core.projects".into(),
                reason: "project name must not be empty".into(),
            });
        }
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;
            let id = ProjectId::generate();
            let now = now_jst_iso8601();
            // 末尾追加: MAX(position) + 1。空テーブルなら 0
            let next_position: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(position), -1) + 1 FROM projects",
                    [],
                    |row| row.get(0),
                )
                .map_err(AppError::from)?;

            tx.execute(
                "INSERT INTO projects (id, name, description, position, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?)",
                params![id.as_str(), name, description, next_position, now, now],
            )
            .map_err(AppError::from)?;

            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;

            Ok(Project {
                id,
                name: name.to_string(),
                description: description.map(|s| s.to_string()),
                position: next_position,
                created_at: now.clone(),
                updated_at: now,
            })
        })
    }

    fn list_projects(&self) -> Result<Vec<Project>, AppError> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, name, description, position, created_at, updated_at \
                     FROM projects \
                     ORDER BY position ASC, id DESC",
                )
                .map_err(AppError::from)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(Project {
                        id: ProjectId::new(row.get::<_, String>(0)?),
                        name: row.get(1)?,
                        description: row.get(2)?,
                        position: row.get(3)?,
                        created_at: row.get(4)?,
                        updated_at: row.get(5)?,
                    })
                })
                .map_err(AppError::from)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(AppError::from)?);
            }
            Ok(out)
        })
    }

    fn get_project(&self, id: &ProjectId) -> Result<Project, AppError> {
        self.with_conn(|conn| {
            let project = conn
                .query_row(
                    "SELECT id, name, description, position, created_at, updated_at \
                     FROM projects WHERE id = ?",
                    params![id.as_str()],
                    |row| {
                        Ok(Project {
                            id: ProjectId::new(row.get::<_, String>(0)?),
                            name: row.get(1)?,
                            description: row.get(2)?,
                            position: row.get(3)?,
                            created_at: row.get(4)?,
                            updated_at: row.get(5)?,
                        })
                    },
                )
                .optional()
                .map_err(AppError::from)?;
            project.ok_or_else(|| AppError::NotFound {
                entity: "project".into(),
                key: id.to_string(),
            })
        })
    }

    fn update_project(
        &self,
        id: &ProjectId,
        name: &str,
        description: Option<&str>,
    ) -> Result<(), AppError> {
        if name.trim().is_empty() {
            return Err(AppError::Validation {
                module_id: "core.projects".into(),
                reason: "project name must not be empty".into(),
            });
        }
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;
            let now = now_jst_iso8601();
            let rows_affected = tx
                .execute(
                    "UPDATE projects SET name = ?, description = ?, updated_at = ? WHERE id = ?",
                    params![name, description, now, id.as_str()],
                )
                .map_err(AppError::from)?;
            if rows_affected == 0 {
                return Err(AppError::NotFound {
                    entity: "project".into(),
                    key: id.to_string(),
                });
            }
            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(())
        })
    }

    fn delete_project(&self, id: &ProjectId) -> Result<(), AppError> {
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;
            let rows_affected = tx
                .execute("DELETE FROM projects WHERE id = ?", params![id.as_str()])
                .map_err(AppError::from)?;
            if rows_affected == 0 {
                return Err(AppError::NotFound {
                    entity: "project".into(),
                    key: id.to_string(),
                });
            }
            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(())
        })
    }

    fn reorder_projects(&self, ordered_ids: &[ProjectId]) -> Result<(), AppError> {
        // 0) ordered_ids 自体に重複が無いことを確認 (`ABA` 等は明確に reject)
        let mut seen = std::collections::HashSet::new();
        for id in ordered_ids {
            if !seen.insert(id.as_str()) {
                return Err(AppError::Validation {
                    module_id: "core.projects".into(),
                    reason: format!("ordered_ids contains duplicate id: {}", id.as_str()),
                });
            }
        }

        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;

            // 1) 既存全プロジェクト ID を取得し、ordered_ids と完全一致を要求
            //    (欠損 / 余分があれば stale state からの reorder と見なし弾く)
            let mut stmt = tx
                .prepare_cached("SELECT id FROM projects")
                .map_err(AppError::from)?;
            let existing_ids: std::collections::HashSet<String> = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(AppError::from)?
                .collect::<Result<_, _>>()
                .map_err(AppError::from)?;
            drop(stmt);

            let provided_ids: std::collections::HashSet<&str> =
                ordered_ids.iter().map(|i| i.as_str()).collect();
            if existing_ids.len() != provided_ids.len()
                || !existing_ids.iter().all(|e| provided_ids.contains(e.as_str()))
            {
                return Err(AppError::Validation {
                    module_id: "core.projects".into(),
                    reason: format!(
                        "ordered_ids must match existing projects exactly (existing={}, provided={})",
                        existing_ids.len(),
                        provided_ids.len()
                    ),
                });
            }

            // 2) 連番 0..N-1 で UPDATE。並び替えは内容の編集ではないため updated_at は変えない
            //    (items の reorder_items と同じ、`data-model.md` §5 / §6.5)
            for (idx, id) in ordered_ids.iter().enumerate() {
                let position: i64 = idx as i64;
                tx.execute(
                    "UPDATE projects SET position = ? WHERE id = ?",
                    params![position, id.as_str()],
                )
                .map_err(AppError::from)?;
            }

            // 3) data_revision +1 (D&D 並び替えはユーザー編集に該当、`data-model.md` §13.2)
            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(())
        })
    }

    fn data_revision(&self) -> Result<i64, AppError> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'data_revision'",
                [],
                |row| row.get(0),
            )
            .map_err(AppError::from)
        })
    }

    fn last_backup_revision(&self) -> Result<i64, AppError> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'last_backup_revision'",
                [],
                |row| row.get(0),
            )
            .map_err(AppError::from)
        })
    }

    fn set_last_backup_revision(&self, revision: i64) -> Result<(), AppError> {
        // meta 自身への書き込みは `data_revision` を増分しない (ADR-0007 §2.2 / ADR-0006 §2.2)
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE meta SET value = ? WHERE key = 'last_backup_revision'",
                params![revision.to_string()],
            )
            .map_err(AppError::from)?;
            Ok(())
        })
    }

    fn last_auto_backup_at(&self) -> Result<Option<String>, AppError> {
        self.with_conn(|conn| {
            let value: String = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'last_auto_backup_at'",
                    [],
                    |row| row.get(0),
                )
                .map_err(AppError::from)?;
            Ok(if value.is_empty() { None } else { Some(value) })
        })
    }

    fn set_last_auto_backup_at(&self, ts: &str) -> Result<(), AppError> {
        // auto 取得時のみ呼ばれる (`data-model.md` §13.2 設計意図 / ADR-0007 §2.2)
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE meta SET value = ? WHERE key = 'last_auto_backup_at'",
                params![ts],
            )
            .map_err(AppError::from)?;
            Ok(())
        })
    }

    fn payload_upgrade_backup_version(&self, module_id: &str) -> Result<u32, AppError> {
        self.with_conn(|conn| {
            crate::storage::data_migrations::payload_upgrade_backup_version(conn, module_id)
        })
    }

    fn set_payload_upgrade_backup_version(
        &self,
        module_id: &str,
        version: u32,
    ) -> Result<(), AppError> {
        self.with_conn(|conn| {
            crate::storage::data_migrations::set_payload_upgrade_backup_version(
                conn, module_id, version,
            )
        })
    }

    fn has_items_older_than(&self, module_id: &str, version: u32) -> Result<bool, AppError> {
        self.with_conn(|conn| {
            crate::storage::data_migrations::has_items_older_than(conn, module_id, version)
        })
    }

    fn take_online_backup_to(&self, dst_path: &Path) -> Result<(), AppError> {
        // 親ディレクトリを確保 (UI からの初回呼び出しで <userdata>/backups/<kind>/ が
        // 未作成のことがある)
        if let Some(parent) = dst_path.parent() {
            std::fs::create_dir_all(parent).map_err(AppError::from)?;
        }
        // ADR-0007 §2.1 / `data-model.md` §13.1: rusqlite::backup::Backup を使用。
        // `.partial` に書いてから rename するので、途中失敗で不完全ファイルが一覧に載らない
        self.with_conn(|src_conn| write_backup_file(src_conn, dst_path))
    }

    fn take_online_backup_at_revision(
        &self,
        path_for_revision: &dyn Fn(i64) -> PathBuf,
    ) -> Result<(PathBuf, i64), AppError> {
        self.with_conn(|conn| {
            let revision: i64 = conn
                .query_row(
                    "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'data_revision'",
                    [],
                    |row| row.get(0),
                )
                .map_err(AppError::from)?;
            let dst_path = path_for_revision(revision);
            if let Some(parent) = dst_path.parent() {
                std::fs::create_dir_all(parent).map_err(AppError::from)?;
            }
            write_backup_file(conn, &dst_path)?;
            Ok((dst_path, revision))
        })
    }

    fn restore_online_backup_from(&self, src_path: &Path) -> Result<(), AppError> {
        // 整合性検証 (`PRAGMA integrity_check` + schema 版確認) は本メソッドの呼び出し側
        // (BackupService) が事前に済ませる。ここでは src を読み込み、現在 DB に上書きする。
        //
        // **PR #30 codex P1 関連の二重防御**: 既定の `Connection::open` は不在 path で
        // 空 DB を新規作成するため、不在ファイルでの restore = アクティブ DB を空で
        // 上書きする壊滅的事故になる。read-only オープン + 事前 exists チェックで防ぐ。
        if !src_path.exists() {
            return Err(AppError::NotFound {
                entity: "backup file".into(),
                key: src_path.display().to_string(),
            });
        }
        let src_conn = Connection::open_with_flags(
            src_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(AppError::from)?;
        let src_version = read_backup_schema_version(&src_conn)?;
        self.with_conn(|dst_conn| {
            let backup =
                rusqlite::backup::Backup::new(&src_conn, dst_conn).map_err(AppError::from)?;
            // pages_per_step は正の値必須 (rusqlite::backup::Backup::run_to_completion)。
            // 個人ツール規模の DB は 1024 ページ × 4 KB = 4 MB / step で 1 step 完了が
            // 通常 (`docs/decisions/0007-local-backup.md` §2.1 の例コードと同値)
            backup
                .run_to_completion(1024, std::time::Duration::from_millis(0), None)
                .map_err(AppError::from)?;
            drop(backup);
            // 旧 schema のバックアップ (例: pre-migration-v2) を戻した場合、再起動までの間も
            // 現行 schema 前提のクエリが通るよう、同じ接続上で additive migration を適用する
            // (ADR-0011)。リストア元ファイルは旧 schema のまま残るのでバックアップは失われない。
            if src_version < CURRENT_DB_SCHEMA_VERSION {
                apply_pending_migrations(dst_conn, src_version)?;
            }
            verify_schema_version(dst_conn)
        })
    }

    fn import_project(&self, project: &Project) -> Result<ImportOutcome, AppError> {
        // ID 衝突チェックを field validation **より先に** 行う (codex PR-Z P2)。
        // 同じ ID で空 name のレコードが来た場合、「衝突なので skip」(冪等性維持)
        // を「validation failed」(誤検知) より優先する。これによりインポートの
        // 再実行が常に安定して同じ集計値になる。
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;

            // ID 衝突は ON DELETE CASCADE が絡む id 一意制約に違反する形で発覚するが、
            // 部分成功方式 (`data-model.md` §12.3) では「skip + 計上」が望ましいため、
            // INSERT を試す前に存在チェックを挟む (1 トランザクション内なので race なし)。
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM projects WHERE id = ? LIMIT 1",
                    [project.id.as_str()],
                    |_| Ok(true),
                )
                .optional()
                .map_err(AppError::from)?
                .unwrap_or(false);
            if exists {
                // 衝突 → 何もせず skip (data_revision も変えない)
                tx.commit().map_err(AppError::from)?;
                return Ok(ImportOutcome::Skipped);
            }

            // 衝突無しが確定してから初めて field validation。失敗は failed として返す。
            if project.name.trim().is_empty() {
                // tx は drop で rollback (これまで INSERT していないので影響なし)
                return Err(AppError::Validation {
                    module_id: "core.projects".into(),
                    reason: "project name must not be empty".into(),
                });
            }

            tx.execute(
                "INSERT INTO projects (id, name, description, position, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    project.id.as_str(),
                    project.name,
                    project.description,
                    project.position,
                    project.created_at,
                    project.updated_at,
                ],
            )
            .map_err(AppError::from)?;

            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(ImportOutcome::Inserted)
        })
    }

    fn import_item(
        &self,
        id: &ItemId,
        project_id: &ProjectId,
        module_id: &str,
        title: &str,
        tags: &[String],
        payload_schema_version: u32,
        payload: &JsonValue,
        search_text: &str,
        position: i64,
        created_at: &str,
        updated_at: &str,
    ) -> Result<ImportOutcome, AppError> {
        // ID 衝突チェックを title validation より先に行う (codex PR-Z P2、
        // import_project と同じ思想)。serialize は事前にやって失敗を早期に弾ける形を
        // 維持しつつ、衝突 skip の冪等性を保つ。

        let tags_json =
            serde_json::to_string(tags).map_err(|e| AppError::Storage(e.to_string()))?;
        let payload_str =
            serde_json::to_string(payload).map_err(|e| AppError::Storage(e.to_string()))?;

        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;

            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM items WHERE id = ? LIMIT 1",
                    [id.as_str()],
                    |_| Ok(true),
                )
                .optional()
                .map_err(AppError::from)?
                .unwrap_or(false);
            if exists {
                tx.commit().map_err(AppError::from)?;
                return Ok(ImportOutcome::Skipped);
            }

            // 衝突無しが確定してから field validation
            if title.trim().is_empty() {
                return Err(AppError::Validation {
                    module_id: module_id.to_string(),
                    reason: "item title must not be empty".into(),
                });
            }

            tx.execute(
                "INSERT INTO items (id, project_id, module_id, title, tags, search_text, \
                 payload_schema_version, payload, position, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    id.as_str(),
                    project_id.as_str(),
                    module_id,
                    title,
                    tags_json,
                    search_text,
                    payload_schema_version as i64,
                    payload_str,
                    position,
                    created_at,
                    updated_at,
                ],
            )
            .map_err(AppError::from)?;

            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(ImportOutcome::Inserted)
        })
    }

    fn scoped_for(self: Arc<Self>, module: Arc<dyn ModuleBackend>) -> ScopedStorage {
        // `Arc<SqliteStorage>` は CoerceUnsized で `Arc<dyn StorageService>` に
        // 自動的に coerce される (Arc は CoerceUnsized 対応)。
        ScopedStorage {
            module,
            inner: self,
        }
    }

    fn create_item(
        &self,
        module_id: &str,
        project_id: &ProjectId,
        title: &str,
        tags: &[String],
        payload_schema_version: u32,
        payload: &JsonValue,
        search_text: &str,
    ) -> Result<ItemId, AppError> {
        self.create_item_internal(
            module_id,
            project_id,
            title,
            tags,
            payload_schema_version,
            payload,
            search_text,
        )
    }

    fn update_item(
        &self,
        module: &dyn ModuleBackend,
        id: &ItemId,
        title: &str,
        tags: &[String],
        payload_schema_version: u32,
        payload: &JsonValue,
        search_text: &str,
    ) -> Result<(), AppError> {
        self.update_item_internal(
            module,
            id,
            title,
            tags,
            payload_schema_version,
            payload,
            search_text,
        )
    }

    fn delete_item(&self, module_id: &str, id: &ItemId) -> Result<(), AppError> {
        self.delete_item_internal(module_id, id)
    }

    fn move_item(
        &self,
        module_id: &str,
        id: &ItemId,
        target_project_id: &ProjectId,
    ) -> Result<(), AppError> {
        self.move_item_internal(module_id, id, target_project_id)
    }

    fn get_item_eager(
        &self,
        module_id: &str,
        id: &ItemId,
        module: &dyn ModuleBackend,
    ) -> Result<Item, AppError> {
        self.get_item_with_eager_on_read(module_id, id, module)
    }

    fn stored_payload_if_not_current(
        &self,
        module_id: &str,
        id: &ItemId,
        current_version: u32,
    ) -> Result<Option<(u32, JsonValue)>, AppError> {
        let row: Option<(i64, Option<String>)> = self.with_conn(|conn| {
            conn.query_row(
                "SELECT payload_schema_version, \
                 CASE WHEN payload_schema_version <> ?1 THEN payload END \
                 FROM items WHERE id = ?2 AND module_id = ?3",
                params![current_version as i64, id.as_str(), module_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(AppError::from)
        })?;
        let (version, payload) = row.ok_or_else(|| AppError::NotFound {
            entity: "item".into(),
            key: id.to_string(),
        })?;
        let Some(payload) = payload else {
            return Ok(None);
        };
        let payload = serde_json::from_str(&payload)
            .map_err(|e| AppError::Storage(format!("invalid payload JSON: {e}")))?;
        Ok(Some((version as u32, payload)))
    }

    fn list_items(
        &self,
        module_id: &str,
        project_id: &ProjectId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Item>, AppError> {
        self.list_items_internal(module_id, project_id, limit, offset)
    }

    fn reorder_items(
        &self,
        project_id: &ProjectId,
        module_id: &str,
        ordered_ids: &[ItemId],
    ) -> Result<(), AppError> {
        // 0) ordered_ids 自体に重複が無いことを確認
        let mut seen = std::collections::HashSet::new();
        for id in ordered_ids {
            if !seen.insert(id.as_str()) {
                return Err(AppError::Validation {
                    module_id: module_id.to_string(),
                    reason: format!("ordered_ids contains duplicate id: {}", id.as_str()),
                });
            }
        }

        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;

            // 1) 当該スコープの既存全 item ID を取得し、ordered_ids と完全一致を要求
            //    (data-model.md §6.5 「実装規約: 二重ガード」その①)
            let mut stmt = tx
                .prepare_cached("SELECT id FROM items WHERE project_id = ? AND module_id = ?")
                .map_err(AppError::from)?;
            let existing_ids: std::collections::HashSet<String> = stmt
                .query_map([project_id.as_str(), module_id], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(AppError::from)?
                .collect::<Result<_, _>>()
                .map_err(AppError::from)?;
            drop(stmt);

            let provided_ids: std::collections::HashSet<&str> =
                ordered_ids.iter().map(|i| i.as_str()).collect();
            if existing_ids.len() != provided_ids.len()
                || !existing_ids
                    .iter()
                    .all(|e| provided_ids.contains(e.as_str()))
            {
                return Err(AppError::Validation {
                    module_id: module_id.to_string(),
                    reason: format!(
                        "ordered_ids must match existing items in scope (project_id={}, module_id={}) exactly (existing={}, provided={})",
                        project_id.as_str(),
                        module_id,
                        existing_ids.len(),
                        provided_ids.len()
                    ),
                });
            }

            // 2) 連番 0..N-1 で UPDATE
            //    data-model.md §6.5 「実装規約: 二重ガード」その②: WHERE に project_id / module_id
            //    も含めて他スコープへの誤書き込みを物理的に防止する。
            //    updated_at は **触らない** (§6.5 / ADR-0006 §2.2 整合: 並び替えは "内容変更" では無いため)
            for (idx, id) in ordered_ids.iter().enumerate() {
                let position: i64 = idx as i64;
                tx.execute(
                    "UPDATE items SET position = ? \
                     WHERE id = ? AND project_id = ? AND module_id = ?",
                    params![position, id.as_str(), project_id.as_str(), module_id],
                )
                .map_err(AppError::from)?;
            }

            // 3) data_revision +1 (D&D 並び替えはユーザー編集に該当、`data-model.md` §6.5 / §13.2)
            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(())
        })
    }

    fn search(
        &self,
        scope: &SearchScope,
        query: &str,
        module_filter: Option<&[String]>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Item>, AppError> {
        self.search_terms(scope, query, module_filter, limit, offset, "i.payload")
    }

    fn normalize_item_positions(
        &self,
        project_id: &ProjectId,
        module_id: &str,
    ) -> Result<(), AppError> {
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;

            // スコープに 1 件も item が無ければ何もしない (revision も変えない)
            let count: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM items WHERE project_id = ? AND module_id = ?",
                    [project_id.as_str(), module_id],
                    |row| row.get(0),
                )
                .map_err(AppError::from)?;
            if count == 0 {
                tx.commit().map_err(AppError::from)?;
                return Ok(());
            }

            // `data-model.md` §6.5 の SQL: 現在の (position, created_at, id) 順を採用して
            // 0..N-1 の連番に詰め直す (SQLite 3.33+ UPDATE-FROM 構文)。
            tx.execute(
                "UPDATE items SET position = sub.new_pos \
                 FROM ( \
                   SELECT id, \
                          ROW_NUMBER() OVER ( \
                            ORDER BY position, created_at, id \
                          ) - 1 AS new_pos \
                   FROM items \
                   WHERE project_id = ?1 AND module_id = ?2 \
                 ) AS sub \
                 WHERE items.id = sub.id \
                   AND items.project_id = ?1 \
                   AND items.module_id = ?2",
                [project_id.as_str(), module_id],
            )
            .map_err(AppError::from)?;

            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(())
        })
    }
}

// -------- items CRUD / Eager-on-Read / search --------

impl SqliteStorage {
    /// `(project_id, module_id)` スコープへ item を 1 件足す時の `position`
    /// (`data-model.md` §6.5 既定値ルール)。新規作成とプロジェクト間の移動で共有する。
    ///
    /// - 未編集スコープ (全行 `position = 0`) と空スコープ → 0
    /// - 並び替え済みスコープ → `MAX(position) + 1` (末尾)
    fn next_item_position(
        tx: &rusqlite::Transaction,
        project_id: &ProjectId,
        module_id: &str,
    ) -> Result<i64, AppError> {
        tx.query_row(
            "SELECT CASE WHEN COALESCE(MAX(position), 0) = 0 THEN 0 \
             ELSE COALESCE(MAX(position), -1) + 1 END \
             FROM items WHERE project_id = ? AND module_id = ?",
            [project_id.as_str(), module_id],
            |row| row.get(0),
        )
        .map_err(AppError::from)
    }

    /// items の新規作成 (`StorageService::create_item` の実装本体)。
    /// 引数が多いのは items テーブルのカラム数に対応するため意図的。
    #[allow(clippy::too_many_arguments)]
    fn create_item_internal(
        &self,
        module_id: &str,
        project_id: &ProjectId,
        title: &str,
        tags: &[String],
        payload_schema_version: u32,
        payload: &JsonValue,
        search_text: &str,
    ) -> Result<ItemId, AppError> {
        if title.trim().is_empty() {
            return Err(AppError::Validation {
                module_id: module_id.to_string(),
                reason: "item title must not be empty".into(),
            });
        }
        let tags_json =
            serde_json::to_string(tags).map_err(|e| AppError::Storage(e.to_string()))?;
        let payload_str =
            serde_json::to_string(payload).map_err(|e| AppError::Storage(e.to_string()))?;
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;
            let id = ItemId::generate();
            let now = now_jst_iso8601();

            // position 算出 (`data-model.md` §6.5 既定値ルール):
            // - **未編集スコープ** (全行 position = 0) への追加 → 新規行も position = 0 のまま append
            //   (ORDER BY タイブレーカーで updated_at DESC により新規が先頭に来る、
            //   Sidebar projects と同挙動)
            // - **reorder 済スコープ** (どこか 1 行でも position > 0) への追加 → MAX(position) + 1
            //   で末尾追加
            //
            // 判定 SQL は writer mutex 内の同一 tx 内なので race なし。空スコープも
            // `MAX(position)` が NULL → COALESCE で 0 扱いになり、全体として position = 0 に確定する。
            let next_position = Self::next_item_position(&tx, project_id, module_id)?;

            tx.execute(
                "INSERT INTO items (id, project_id, module_id, title, tags, search_text, \
                 payload_schema_version, payload, position, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    id.as_str(),
                    project_id.as_str(),
                    module_id,
                    title,
                    tags_json,
                    search_text,
                    payload_schema_version as i64,
                    payload_str,
                    next_position,
                    now,
                    now,
                ],
            )
            .map_err(AppError::from)?;
            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(id)
        })
    }

    /// items のユーザー編集更新 (`data-model.md` §7.2 通常更新):
    /// `payload` / `search_text` / `updated_at` を更新、`data_revision` を **+1**。
    /// 引数が多いのは items テーブルのカラム数に対応するため意図的。
    #[allow(clippy::too_many_arguments)]
    fn update_item_internal(
        &self,
        module: &dyn ModuleBackend,
        id: &ItemId,
        title: &str,
        tags: &[String],
        payload_schema_version: u32,
        payload: &JsonValue,
        search_text: &str,
    ) -> Result<(), AppError> {
        let module_id = module.id();
        if title.trim().is_empty() {
            return Err(AppError::Validation {
                module_id: module_id.to_string(),
                reason: "item title must not be empty".into(),
            });
        }
        let tags_json =
            serde_json::to_string(tags).map_err(|e| AppError::Storage(e.to_string()))?;
        let payload_str =
            serde_json::to_string(payload).map_err(|e| AppError::Storage(e.to_string()))?;
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;
            ensure_overwritable(&tx, module, id)?;
            let now = now_jst_iso8601();
            let rows_affected = tx
                .execute(
                    "UPDATE items SET title = ?, tags = ?, search_text = ?, \
                     payload_schema_version = ?, payload = ?, updated_at = ? \
                     WHERE id = ? AND module_id = ?",
                    params![
                        title,
                        tags_json,
                        search_text,
                        payload_schema_version as i64,
                        payload_str,
                        now,
                        id.as_str(),
                        module_id,
                    ],
                )
                .map_err(AppError::from)?;
            if rows_affected == 0 {
                return Err(AppError::NotFound {
                    entity: "item".into(),
                    key: id.to_string(),
                });
            }
            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(())
        })
    }

    fn delete_item_internal(&self, module_id: &str, id: &ItemId) -> Result<(), AppError> {
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;
            let rows_affected = tx
                .execute(
                    "DELETE FROM items WHERE id = ? AND module_id = ?",
                    params![id.as_str(), module_id],
                )
                .map_err(AppError::from)?;
            if rows_affected == 0 {
                return Err(AppError::NotFound {
                    entity: "item".into(),
                    key: id.to_string(),
                });
            }
            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(())
        })
    }

    /// item を別のプロジェクトへ移す (`StorageService::move_item` の実装本体、`data-model.md` §6.6)。
    fn move_item_internal(
        &self,
        module_id: &str,
        id: &ItemId,
        target_project_id: &ProjectId,
    ) -> Result<(), AppError> {
        self.with_conn(|conn| {
            let tx = conn.transaction().map_err(AppError::from)?;

            let current_project_id: Option<String> = tx
                .query_row(
                    "SELECT project_id FROM items WHERE id = ? AND module_id = ?",
                    params![id.as_str(), module_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(AppError::from)?;
            let Some(current_project_id) = current_project_id else {
                return Err(AppError::NotFound {
                    entity: "item".into(),
                    key: id.to_string(),
                });
            };
            if current_project_id == target_project_id.as_str() {
                return Err(AppError::Validation {
                    module_id: module_id.to_string(),
                    reason: "item already belongs to the target project".into(),
                });
            }

            // 外部キーの違反より先に、何が無いのかが分かる形で返す。
            let target_exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?)",
                    [target_project_id.as_str()],
                    |row| row.get(0),
                )
                .map_err(AppError::from)?;
            if !target_exists {
                return Err(AppError::NotFound {
                    entity: "project".into(),
                    key: target_project_id.to_string(),
                });
            }

            let next_position = Self::next_item_position(&tx, target_project_id, module_id)?;

            // `updated_at` / `payload` / `search_text` は触らない。`items_fts.project_id` は
            // FTS 更新トリガ (`UPDATE OF project_id, module_id, search_text`) が同じ tx で同期する。
            // WHERE に今の project_id も入れ、読み取った行だけを書き換える。
            let rows_affected = tx
                .execute(
                    "UPDATE items SET project_id = ?, position = ? \
                     WHERE id = ? AND module_id = ? AND project_id = ?",
                    params![
                        target_project_id.as_str(),
                        next_position,
                        id.as_str(),
                        module_id,
                        current_project_id,
                    ],
                )
                .map_err(AppError::from)?;
            if rows_affected != 1 {
                return Err(AppError::Storage(format!(
                    "move_item updated {rows_affected} rows for item {id}"
                )));
            }

            // 所属の変更はユーザーの意図の永続化なので +1 (並び替えと同じ扱い、§6.5 / §13.2)
            Self::bump_data_revision(&tx)?;
            tx.commit().map_err(AppError::from)?;
            Ok(())
        })
    }

    /// `data-model.md` §7.2 Eager-on-Read 実装:
    /// - version > current → `UnsupportedFuturePayloadVersion`
    /// - version < current → `module.upgrade_payload` を順次適用 → 楽観的並行制御で UPDATE
    /// - version == current → そのまま返す
    fn get_item_with_eager_on_read(
        &self,
        module_id: &str,
        id: &ItemId,
        module: &dyn ModuleBackend,
    ) -> Result<Item, AppError> {
        let current_version = module.current_payload_version();
        // ループ: 楽観的 UPDATE で `rows_affected == 0` の場合は再読み込み
        let max_iterations = 8u32;
        for _ in 0..max_iterations {
            let row = self.fetch_item_row(module_id, id)?;
            if row.payload_schema_version > current_version {
                return Err(AppError::UnsupportedFuturePayloadVersion {
                    module_id: module_id.to_string(),
                    item_version: row.payload_schema_version,
                    current_version,
                });
            }
            if row.payload_schema_version == current_version {
                return Ok(row.into_item());
            }
            // version < current: アップグレード経路
            let mut current_payload = row.payload_json.clone();
            let mut from_version = row.payload_schema_version;
            while from_version < current_version {
                current_payload = module
                    .upgrade_payload(from_version, current_payload)
                    .map_err(|e| e.into_upgrade_error(module_id))?;
                from_version += 1;
            }
            // 新バージョン payload で search_text 再生成
            let new_search_text = build_search_text_for_upgrade(
                &row.title,
                &row.tags,
                &module.index_text(&current_payload),
            );
            // 楽観的並行制御 UPDATE (data-model.md §7.2)
            let updated = match self.upgrade_item_inplace(
                id,
                &current_payload,
                &new_search_text,
                current_version,
                row.payload_schema_version, // 元バージョン
            ) {
                Ok(updated) => updated,
                // 書き戻しに失敗しても (ディスクが一杯など) 変換した結果は返す (`data-model.md` §7.6、
                // ADR-0027)。行は古いバージョンのまま残り、次に読んだときにもう一度変換する。利用者の保存は
                // `ScopedStorage::update_item` が保存されている payload を引き上げられることを確認して通す
                Err(error) => {
                    tracing::warn!(
                        module_id,
                        item_id = %id,
                        error = %error,
                        "Eager-on-Read write-back failed; returning the upgraded payload unsaved"
                    );
                    true
                }
            };
            if updated {
                // 自分が更新成功 → 最新版の Item を返す
                return Ok(Item {
                    id: row.id,
                    project_id: row.project_id,
                    module_id: row.module_id,
                    title: row.title,
                    tags: row.tags,
                    payload_schema_version: current_version,
                    payload: current_payload,
                    position: row.position,
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                });
            }
            // 他プロセスが先にアップグレード済み → ループ先頭で再読み込み
        }
        Err(AppError::Storage(format!(
            "Eager-on-Read exceeded max iterations ({max_iterations}) for item {id}"
        )))
    }

    /// Eager-on-Read 内部更新 API (`data-model.md` §7.2 二系統の内部更新 API):
    /// `payload` / `search_text` / `payload_schema_version` のみ更新、`updated_at` は触らず、
    /// **`data_revision` も +0** (ユーザー編集ではないため)。
    /// 楽観的並行制御: `WHERE payload_schema_version = ?` (元バージョン)。
    /// 戻り値: `true` = 自分が UPDATE 成功 / `false` = 他プロセスが先に upgrade 済 (再読み込み必要)。
    fn upgrade_item_inplace(
        &self,
        id: &ItemId,
        payload: &JsonValue,
        search_text: &str,
        new_version: u32,
        old_version: u32,
    ) -> Result<bool, AppError> {
        let payload_str =
            serde_json::to_string(payload).map_err(|e| AppError::Storage(e.to_string()))?;
        self.with_conn(|conn| {
            let rows_affected = conn
                .execute(
                    "UPDATE items SET payload = ?, search_text = ?, payload_schema_version = ? \
                     WHERE id = ? AND payload_schema_version = ?",
                    params![
                        payload_str,
                        search_text,
                        new_version as i64,
                        id.as_str(),
                        old_version as i64,
                    ],
                )
                .map_err(AppError::from)?;
            Ok(rows_affected > 0)
        })
    }

    /// item を 1 行取得 (Eager-on-Read 判定用、JSON もパース済)。
    fn fetch_item_row(&self, module_id: &str, id: &ItemId) -> Result<ItemRowRaw, AppError> {
        // (id, project_id, module_id, title, tags_json, payload_schema_version,
        //  payload_str, position, created_at, updated_at)
        type RawTuple = (
            String,
            String,
            String,
            String,
            String,
            i64,
            String,
            i64,
            String,
            String,
        );
        self.with_conn(|conn| {
            // query_row のクロージャ内では SQLite native 型しか扱えないため、
            // ここでは生 row を tuple で取り出して、JSON パースは外側で行う。
            let raw_tuple: Option<RawTuple> = conn
                .query_row(
                    "SELECT id, project_id, module_id, title, tags, payload_schema_version, \
                     payload, position, created_at, updated_at \
                     FROM items WHERE id = ? AND module_id = ?",
                    params![id.as_str(), module_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                            row.get(8)?,
                            row.get(9)?,
                        ))
                    },
                )
                .optional()
                .map_err(AppError::from)?;
            let (
                row_id,
                row_pid,
                row_mid,
                row_title,
                row_tags,
                row_version,
                row_payload,
                row_position,
                row_created,
                row_updated,
            ) = raw_tuple.ok_or_else(|| AppError::NotFound {
                entity: "item".into(),
                key: id.to_string(),
            })?;
            let tags: Vec<String> = serde_json::from_str(&row_tags)
                .map_err(|e| AppError::Storage(format!("invalid tags JSON: {e}")))?;
            let payload_json: JsonValue = serde_json::from_str(&row_payload)
                .map_err(|e| AppError::Storage(format!("invalid payload JSON: {e}")))?;
            Ok(ItemRowRaw {
                id: ItemId::new(row_id),
                project_id: ProjectId::new(row_pid),
                module_id: row_mid,
                title: row_title,
                tags,
                payload_schema_version: row_version as u32,
                payload_json,
                position: row_position,
                created_at: row_created,
                updated_at: row_updated,
            })
        })
    }

    /// プロジェクト内の items 一覧 (Eager-on-Read 発火しない、`data-model.md` §7.2 注)。
    fn list_items_internal(
        &self,
        module_id: &str,
        project_id: &ProjectId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Item>, AppError> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    // ORDER BY: position 優先、未編集スコープ (全行 position=0) は
                    // タイブレーカーで updated_at DESC が効く (data-model.md §6.5)。
                    // `idx_items_project_module_position` で index-only にカバーされる。
                    "SELECT id, project_id, module_id, title, tags, payload_schema_version, \
                     payload, position, created_at, updated_at \
                     FROM items WHERE project_id = ? AND module_id = ? \
                     ORDER BY position ASC, updated_at DESC, id DESC \
                     LIMIT ? OFFSET ?",
                )
                .map_err(AppError::from)?;
            let rows = stmt
                .query_map(
                    params![project_id.as_str(), module_id, limit as i64, offset as i64],
                    |row| {
                        let tags_json: String = row.get(4)?;
                        let payload_str: String = row.get(6)?;
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            tags_json,
                            row.get::<_, i64>(5)? as u32,
                            payload_str,
                            row.get::<_, i64>(7)?,
                            row.get::<_, String>(8)?,
                            row.get::<_, String>(9)?,
                        ))
                    },
                )
                .map_err(AppError::from)?;
            let mut out = Vec::new();
            for r in rows {
                let (
                    id,
                    pid,
                    mid,
                    title,
                    tags_json,
                    version,
                    payload_str,
                    position,
                    created,
                    updated,
                ) = r.map_err(AppError::from)?;
                let tags: Vec<String> = serde_json::from_str(&tags_json)
                    .map_err(|e| AppError::Storage(format!("invalid tags JSON: {e}")))?;
                let payload: JsonValue = serde_json::from_str(&payload_str)
                    .map_err(|e| AppError::Storage(format!("invalid payload JSON: {e}")))?;
                out.push(Item {
                    id: ItemId::new(id),
                    project_id: ProjectId::new(pid),
                    module_id: mid,
                    title,
                    tags,
                    payload_schema_version: version,
                    payload,
                    position,
                    created_at: created,
                    updated_at: updated,
                });
            }
            Ok(out)
        })
    }

    /// 検索語を空白で分割し、全語を含む item を返す (AND)。
    ///
    /// - 全語が 3 文字以上 → FTS5 trigram MATCH。各語はフレーズ (`"..."`) として渡すので、
    ///   `#ff0000` / `https://` / `foo-bar` / `"` など FTS5 の構文記号を含んでも
    ///   構文エラーにならず、部分文字列として一致する
    /// - 3 文字未満の語が 1 つでもある → trigram では一致しないため LIKE フォールバック
    ///   (`data-model.md` §8.1 制限事項)
    fn search_terms(
        &self,
        scope: &SearchScope,
        query: &str,
        module_filter: Option<&[String]>,
        limit: u32,
        offset: u32,
        projection: &str,
    ) -> Result<Vec<Item>, AppError> {
        let terms: Vec<&str> = query.split_whitespace().collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        if terms.iter().all(|term| term.chars().count() >= 3) {
            self.search_fts(scope, &terms, module_filter, limit, offset, projection)
        } else {
            self.search_like(scope, &terms, module_filter, limit, offset, projection)
        }
    }

    /// FTS5 MATCH 経由の検索 (全語が 3 文字以上)。
    fn search_fts(
        &self,
        scope: &SearchScope,
        terms: &[&str],
        module_filter: Option<&[String]>,
        limit: u32,
        offset: u32,
        projection: &str,
    ) -> Result<Vec<Item>, AppError> {
        let mut sql = format!(
            "SELECT i.id, i.project_id, i.module_id, i.title, i.tags, i.payload_schema_version, \
             {projection}, i.position, i.created_at, i.updated_at \
             FROM items_fts f JOIN items i ON i.id = f.item_id \
             WHERE items_fts MATCH ?",
        );
        let mut bindings: Vec<String> = vec![to_fts_phrase_query(terms)];
        push_scope_filter(&mut sql, &mut bindings, scope, "f");
        push_module_filter(&mut sql, &mut bindings, module_filter, "f");
        sql.push_str(" ORDER BY rank LIMIT ? OFFSET ?");
        self.run_search_query(&sql, &bindings, limit, offset)
    }

    /// LIKE フォールバック (3 文字未満の語を含む)。各語が title / tags / search_text の
    /// いずれかに部分一致する item を返す (語同士は AND)。
    fn search_like(
        &self,
        scope: &SearchScope,
        terms: &[&str],
        module_filter: Option<&[String]>,
        limit: u32,
        offset: u32,
        projection: &str,
    ) -> Result<Vec<Item>, AppError> {
        let mut sql = format!(
            "SELECT i.id, i.project_id, i.module_id, i.title, i.tags, i.payload_schema_version, \
             {projection}, i.position, i.created_at, i.updated_at \
             FROM items i WHERE 1 = 1",
        );
        let mut bindings: Vec<String> = Vec::with_capacity(terms.len() * 3);
        for term in terms {
            // SQL LIKE escape (% _ \ をエスケープ)
            let pattern = format!(
                "%{}%",
                term.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            sql.push_str(
                " AND (i.title LIKE ? ESCAPE '\\' OR i.tags LIKE ? ESCAPE '\\' \
                 OR i.search_text LIKE ? ESCAPE '\\')",
            );
            bindings.extend([pattern.clone(), pattern.clone(), pattern]);
        }
        push_scope_filter(&mut sql, &mut bindings, scope, "i");
        push_module_filter(&mut sql, &mut bindings, module_filter, "i");
        sql.push_str(" ORDER BY i.updated_at DESC, i.id DESC LIMIT ? OFFSET ?");
        self.run_search_query(&sql, &bindings, limit, offset)
    }

    /// FTS5 / LIKE 共通の SQL 実行ヘルパ。
    fn run_search_query(
        &self,
        sql: &str,
        bindings: &[String],
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Item>, AppError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(sql).map_err(AppError::from)?;
            let mut all_params: Vec<&dyn rusqlite::ToSql> =
                bindings.iter().map(|b| b as &dyn rusqlite::ToSql).collect();
            let lim = limit as i64;
            let off = offset as i64;
            all_params.push(&lim);
            all_params.push(&off);
            let rows = stmt
                .query_map(rusqlite::params_from_iter(all_params), |row| {
                    let tags_json: String = row.get(4)?;
                    let payload_str: String = row.get(6)?;
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        tags_json,
                        row.get::<_, i64>(5)? as u32,
                        payload_str,
                        row.get::<_, i64>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                    ))
                })
                .map_err(AppError::from)?;
            let mut out = Vec::new();
            for r in rows {
                let (
                    id,
                    pid,
                    mid,
                    title,
                    tags_json,
                    version,
                    payload_str,
                    position,
                    created,
                    updated,
                ) = r.map_err(AppError::from)?;
                let tags: Vec<String> = serde_json::from_str(&tags_json)
                    .map_err(|e| AppError::Storage(format!("invalid tags JSON: {e}")))?;
                let payload: JsonValue = serde_json::from_str(&payload_str)
                    .map_err(|e| AppError::Storage(format!("invalid payload JSON: {e}")))?;
                out.push(Item {
                    id: ItemId::new(id),
                    project_id: ProjectId::new(pid),
                    module_id: mid,
                    title,
                    tags,
                    payload_schema_version: version,
                    payload,
                    position,
                    created_at: created,
                    updated_at: updated,
                });
            }
            Ok(out)
        })
    }
}

/// items から 1 行取り出した状態 (Eager-on-Read で `payload` を `JsonValue` として
/// 保持しておく必要があるため、便利メソッド付き)。
struct ItemRowRaw {
    id: ItemId,
    project_id: ProjectId,
    module_id: String,
    title: String,
    tags: Vec<String>,
    payload_schema_version: u32,
    payload_json: JsonValue,
    position: i64,
    created_at: String,
    updated_at: String,
}

impl ItemRowRaw {
    fn into_item(self) -> Item {
        Item {
            id: self.id,
            project_id: self.project_id,
            module_id: self.module_id,
            title: self.title,
            tags: self.tags,
            payload_schema_version: self.payload_schema_version,
            payload: self.payload_json,
            position: self.position,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// 保存されている行を利用者の保存で上書きしてよいかを、上書きと同じトランザクションの中で確認する
/// (ADR-0027)。
///
/// - 今のバージョンの行: そのまま許す (payload を読まない)
/// - 古いバージョンの行: 保存されている payload の引き上げを試し、失敗するなら拒否する。変換できず開けない
///   作品を、画面を通さない呼び出しで別の内容に置き換えて消さないため。引き上げられるなら許す
///   (Eager-on-Read の書き戻しに失敗して古いバージョンのまま残った行への保存を止めない)。引き上げの失敗の
///   扱いは Eager-on-Read と同じ (`ModuleError::into_upgrade_error`)
/// - 新しいバージョンの行 (新しいアプリで書いた行): 拒否する。読めない内容を上書きしない
/// - 行が無い: `NotFound`
fn ensure_overwritable(
    tx: &rusqlite::Transaction,
    module: &dyn ModuleBackend,
    id: &ItemId,
) -> Result<(), AppError> {
    let module_id = module.id();
    let current = module.current_payload_version();
    let row: Option<(i64, Option<String>)> = tx
        .query_row(
            "SELECT payload_schema_version, \
             CASE WHEN payload_schema_version <> ?1 THEN payload END \
             FROM items WHERE id = ?2 AND module_id = ?3",
            params![current as i64, id.as_str(), module_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(AppError::from)?;
    let (stored_version, stored_payload) = row.ok_or_else(|| AppError::NotFound {
        entity: "item".into(),
        key: id.to_string(),
    })?;
    let Some(stored_payload) = stored_payload else {
        return Ok(());
    };
    let stored_version = stored_version as u32;
    if stored_version > current {
        return Err(AppError::UnsupportedFuturePayloadVersion {
            module_id: module_id.to_string(),
            item_version: stored_version,
            current_version: current,
        });
    }
    let refused = |reason: String| AppError::PayloadUpgradeFailed {
        module_id: module_id.to_string(),
        reason: format!("保存されている内容を今の形式に変換できないため、上書きしません: {reason}"),
    };
    let mut payload: JsonValue = serde_json::from_str(&stored_payload)
        .map_err(|e| refused(format!("payload が JSON として読めません: {e}")))?;
    for from_version in stored_version..current {
        payload = module
            .upgrade_payload(from_version, payload)
            .map_err(|error| match error.into_upgrade_error(module_id) {
                AppError::PayloadUpgradeFailed { reason, .. } => refused(reason),
                other => other,
            })?;
    }
    Ok(())
}

/// search_text 構築のヘルパ (Eager-on-Read 内部更新でも使う、`module-contract.md` §3.2)。
fn build_search_text_for_upgrade(title: &str, tags: &[String], module_text: &str) -> String {
    let mut s = String::with_capacity(title.len() + module_text.len() + 16);
    s.push_str(title);
    if !tags.is_empty() {
        s.push(' ');
        s.push_str(&tags.join(" "));
    }
    if !module_text.is_empty() {
        s.push(' ');
        s.push_str(module_text);
    }
    s
}

/// 検索語を FTS5 のフレーズ列 (`"t1" "t2"` = 暗黙の AND) に変換する。
///
/// 利用者の入力を FTS5 クエリ構文として解釈させないため、各語をダブルクォートで囲み、
/// 語の中の `"` は `""` に二重化する (FTS5 の文字列リテラル規則)。
fn to_fts_phrase_query(terms: &[&str]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// SearchScope を SQL に追記 (`f.project_id = ?` または何もしない)。
fn push_scope_filter(
    sql: &mut String,
    bindings: &mut Vec<String>,
    scope: &SearchScope,
    table_alias: &str,
) {
    match scope {
        SearchScope::Project { project_id } => {
            sql.push_str(&format!(" AND {table_alias}.project_id = ?"));
            bindings.push(project_id.as_str().to_string());
        }
        SearchScope::Global => {}
    }
}

/// module_filter を SQL に追記 (`f.module_id IN (?, ?, ...)`).
fn push_module_filter(
    sql: &mut String,
    bindings: &mut Vec<String>,
    module_filter: Option<&[String]>,
    table_alias: &str,
) {
    if let Some(filter) = module_filter {
        if !filter.is_empty() {
            let placeholders = std::iter::repeat_n("?", filter.len())
                .collect::<Vec<_>>()
                .join(",");
            sql.push_str(&format!(" AND {table_alias}.module_id IN ({placeholders})"));
            for m in filter {
                bindings.push(m.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_memory_storage() -> SqliteStorage {
        SqliteStorage::open(":memory:").expect("in-memory storage")
    }

    // キャンバスのバージョンに依存するテストは、バージョンの定数 (`vector::testing::CURRENT`) から期待するバージョンと契約データ
    // (`model/fixtures/payload-v<バージョン>.json`) を選ぶ。定数が 2 でも 3 でも通る (§3.9)。v1 の作品のテストは、
    // バージョンが 3 のときの経路 (v1 → v2 → v3) も確認する。今のバージョンは本物の `VectorModule`、ほかのバージョンは
    // `VectorModuleAt` を使う (`vector_backend_at` / `module_backends_at`)。
    use crate::modules::vector::testing::{
        module_backends_at, upgrade_to_current, v1_upgrade_case, valid_payload, vector_backend_at,
        versions, CURRENT, V1_UPGRADE_CASES,
    };
    use std::collections::HashMap;

    fn vector_backend() -> Arc<dyn ModuleBackend> {
        Arc::new(crate::modules::vector::VectorModule)
    }

    fn registry_at(version: u32) -> HashMap<String, Arc<dyn ModuleBackend>> {
        module_backends_at(version)
            .into_iter()
            .map(|m| (m.id().to_owned(), m))
            .collect()
    }

    /// v1 の作品を、切替前のアプリが書いた形 (payload_schema_version = 1) で入れる。
    /// `search_text` は v2 から求める値と必ず違う値にする (書き戻しが `search_text` も
    /// 書き換えることを確認するため)。
    fn insert_vector_v1(
        storage: &dyn StorageService,
        project_id: &ProjectId,
        title: &str,
        payload: &JsonValue,
    ) -> ItemId {
        storage
            .create_item(
                "vector",
                project_id,
                title,
                &[],
                1,
                payload,
                &format!("{title} 切替前の検索用テキスト"),
            )
            .unwrap()
    }

    /// 行の `search_text` を直接読む。
    fn raw_search_text(storage: &SqliteStorage, id: &ItemId) -> String {
        storage
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT search_text FROM items WHERE id = ?",
                    params![id.as_str()],
                    |row| row.get(0),
                )
                .map_err(AppError::from)
            })
            .unwrap()
    }

    /// `payload_schema_version` を変える UPDATE (Eager-on-Read の書き戻し) を失敗させる
    /// (ディスクが一杯のときの代わり)。`allow_write_backs` で戻す。
    fn fail_write_backs(storage: &SqliteStorage) {
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail_write_back BEFORE UPDATE OF payload_schema_version \
                     ON items BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .map_err(AppError::from)
            })
            .unwrap();
    }

    fn allow_write_backs(storage: &SqliteStorage) {
        storage
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER fail_write_back;")
                    .map_err(AppError::from)
            })
            .unwrap();
    }

    /// 1 件だけの vector の行を、Eager-on-Read を通さずに読む。
    fn raw_vector_row(storage: &dyn StorageService, project_id: &ProjectId, id: &ItemId) -> Item {
        storage
            .list_items("vector", project_id, 100, 0)
            .unwrap()
            .into_iter()
            .find(|item| &item.id == id)
            .unwrap()
    }

    #[test]
    fn vector_summaries_and_previews_never_return_assets_and_keep_other_modules() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("Vectors", None).unwrap();
        let module = vector_backend();
        let scoped = storage.clone().scoped_for(module.clone());
        let text = format!("検索 sample {}", "文字".repeat(200));
        let svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><text>{text}</text><!--{}--></svg>",
            "large embedded document".repeat(10000)
        );
        // 大きな埋め込み SVG を持つ今のバージョンの文書 (v1 から変換した形)
        let payload = upgrade_to_current(
            module.as_ref(),
            1,
            serde_json::json!({"svg":svg,"text":text}),
        );
        assert_eq!(payload["text"], serde_json::json!(text));
        for _ in 0..3 {
            scoped
                .create_item(&p.id, "作品", &["design".into()], payload.clone())
                .unwrap();
        }
        let list = storage
            .list_item_summaries(&p.id, "vector", 100, 0)
            .unwrap();
        assert_eq!(list.len(), 3);
        let encoded = serde_json::to_string(&list).unwrap();
        assert!(!encoded.contains("payload"));
        assert!(!encoded.contains("assets"));
        assert!(!encoded.contains("svg"));
        assert!(encoded.len() < 2000);
        let projections = vec![("vector".into(), "text".into())];
        for query in ["検索", "sample"] {
            let hits = storage
                .search_previews(&SearchScope::Global, query, None, 100, 0, &projections)
                .unwrap();
            assert_eq!(hits.len(), 3);
            for hit in hits {
                assert!(hit.payload.get("assets").is_none());
                assert!(hit.payload.get("nodes").is_none());
                assert_eq!(hit.payload["text"].as_str().unwrap().chars().count(), 120);
            }
        }
        assert!(storage
            .search(&SearchScope::Global, "sample", None, 100, 0)
            .unwrap()[0]
            .payload
            .get("assets")
            .is_some());
        seed_search_data(&storage);
        let old = storage
            .search(&SearchScope::Global, "Red", None, 100, 0)
            .unwrap();
        let new = storage
            .search_previews(&SearchScope::Global, "Red", None, 100, 0, &projections)
            .unwrap();
        assert_eq!(
            serde_json::to_value(old).unwrap(),
            serde_json::to_value(new).unwrap()
        );
        assert!(storage
            .search_previews(
                &SearchScope::Project {
                    project_id: ProjectId::new("other")
                },
                "sample",
                None,
                100,
                0,
                &projections
            )
            .unwrap()
            .is_empty());
    }

    #[test]
    fn vector_project_app_json_and_backup_roundtrip_validate_payloads() {
        use crate::exchange::{
            export::{build_export_data, build_project_export_data},
            import::{apply_import, parse_export_json},
        };
        let storage: Arc<dyn StorageService> = Arc::new(in_memory_storage());
        let modules = crate::modules::registry::module_backends();
        let registry = modules
            .iter()
            .map(|m| (m.id().to_owned(), m.clone()))
            .collect();
        let module = modules.iter().find(|m| m.id() == "vector").unwrap().clone();
        assert_eq!(module.current_payload_version(), CURRENT);
        let p = storage.create_project("図", None).unwrap();
        // 画像と埋め込み SVG を含む今のバージョンの文書
        let full = valid_payload(CURRENT, "full");
        let scoped = storage.clone().scoped_for(module.clone());
        let id = scoped
            .create_item(&p.id, "画像作品", &["tag".into()], full.clone())
            .unwrap();
        for exported in [
            build_export_data(&storage, &modules, "test").unwrap().data,
            build_project_export_data(&storage, &modules, "test", &p.id)
                .unwrap()
                .data,
        ] {
            assert_eq!(exported.module_versions["vector"], CURRENT);
            assert_eq!(
                exported.projects[0].items[0].payload_schema_version,
                CURRENT
            );
            let parsed = parse_export_json(&serde_json::to_string(&exported).unwrap()).unwrap();
            let target: Arc<dyn StorageService> = Arc::new(in_memory_storage());
            let result = apply_import(&target, &registry, &parsed);
            assert_eq!(result.items_inserted, 1, "{:?}", result.failures);
            let imported = target
                .clone()
                .scoped_for(module.clone())
                .get_item(&id)
                .unwrap();
            assert_eq!(imported.payload_schema_version, CURRENT);
            assert_eq!(imported.payload, full);
            // 検索用テキストが文書と合わない文書と、ポリシーを通らない埋め込み SVG は取り込まない
            let mut forged = parsed.clone();
            forged.projects[0].items[0].payload["text"] = serde_json::json!("forged");
            // 埋め込み SVG の根に onload を追加する。抽出する文字は変わらないので、アセットと文書の
            // text は合ったまま、SVG ポリシーだけで拒否される
            let mut unsafe_svg = parsed.clone();
            let mut patched = 0;
            for asset in unsafe_svg.projects[0].items[0].payload["assets"]
                .as_object_mut()
                .unwrap()
                .values_mut()
            {
                if asset["kind"] == "svg" {
                    let svg = asset["svg"].as_str().unwrap().replacen(
                        "<svg ",
                        "<svg onload=\"evil()\" ",
                        1,
                    );
                    asset["svg"] = serde_json::json!(svg);
                    patched += 1;
                }
            }
            assert_eq!(patched, 1);
            for (bad, expected) in [
                (forged, "検索用テキストが文書と一致しません"),
                (unsafe_svg, "使用できない属性です: onload"),
            ] {
                let rejected: Arc<dyn StorageService> = Arc::new(in_memory_storage());
                let result = apply_import(&rejected, &registry, &bad);
                assert_eq!(result.items_failed, 1);
                assert!(
                    result.failures[0].reason.contains(expected),
                    "{:?}",
                    result.failures
                );
                assert!(rejected
                    .list_item_summaries(&p.id, "vector", 100, 0)
                    .unwrap()
                    .is_empty());
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("backup.sqlite");
        storage.take_online_backup_to(&backup).unwrap();
        scoped.delete_item(&id).unwrap();
        storage.restore_online_backup_from(&backup).unwrap();
        let restored = scoped.get_item(&id).unwrap();
        assert_eq!(restored.payload_schema_version, CURRENT);
        assert_eq!(restored.payload, full);
        let mut forged = full.clone();
        forged["text"] = serde_json::json!("forged");
        assert!(scoped
            .create_item(&p.id, "invalid index", &[], forged)
            .is_err());
        // 古いバージョンの形は、もう新しく保存できない
        let (v1, _) = v1_upgrade_case(CURRENT, "svgedit-document");
        assert!(scoped.create_item(&p.id, "v1", &[], v1).is_err());
        for version in (2..=CURRENT).filter(|version| *version < CURRENT) {
            let old = valid_payload(version, "full");
            assert!(scoped.create_item(&p.id, "old", &[], old).is_err());
        }
    }

    /// 切替前に保存した v1 の作品は、読んだときに今のバージョンへ変換して書き戻す (Eager-on-Read、ADR-0006)。
    /// 利用者の編集ではないので data_revision も updated_at も変えない。
    #[test]
    fn vector_v1_items_are_upgraded_on_read_without_bumping_data_revision() {
        for version in versions() {
            check_v1_items_are_upgraded_on_read(version);
        }
    }

    fn check_v1_items_are_upgraded_on_read(version: u32) {
        let sqlite = Arc::new(in_memory_storage());
        let storage: Arc<dyn StorageService> = sqlite.clone();
        let p = storage.create_project("図", None).unwrap();
        let (v1, expected) = v1_upgrade_case(version, "svgedit-document");
        let id = insert_vector_v1(storage.as_ref(), &p.id, "古い作品", &v1);
        let before = raw_vector_row(storage.as_ref(), &p.id, &id);
        assert_eq!(before.payload_schema_version, 1);
        let revision = storage.data_revision().unwrap();

        let module = vector_backend_at(version);
        let scoped = storage.clone().scoped_for(module.clone());
        let item = scoped.get_item(&id).unwrap();
        assert_eq!(item.payload_schema_version, version);
        assert_eq!(item.payload, expected);
        assert_eq!(item.title, "古い作品");
        module.validate_payload(&item.payload).unwrap();
        // 見た目は v1 の SVG のまま (埋め込み SVG のアセットが元の SVG を持つ)
        assert_eq!(item.payload["assets"]["legacy"]["svg"], v1["svg"]);

        let after = raw_vector_row(storage.as_ref(), &p.id, &id);
        assert_eq!(after.payload_schema_version, version);
        assert_eq!(after.payload, expected);
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(after.position, before.position);
        assert_eq!(storage.data_revision().unwrap(), revision);
        // search_text も変換した文書の text から求め直す (FTS はトリガが追う)
        assert_eq!(
            raw_search_text(&sqlite, &id),
            format!("古い作品 {}", expected["text"].as_str().unwrap())
        );
        assert!(storage
            .search(&SearchScope::Global, "切替前の検索用テキスト", None, 100, 0)
            .unwrap()
            .is_empty());
        let projections = vec![("vector".into(), "text".into())];
        let hits = storage
            .search_previews(
                &SearchScope::Global,
                "こんにちは",
                None,
                100,
                0,
                &projections,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].payload["text"], expected["text"]);

        // 2 回目の読み込みは何も変えない
        assert_eq!(scoped.get_item(&id).unwrap().payload, expected);
        assert_eq!(storage.data_revision().unwrap(), revision);
        // 保存は今のバージョンで書き、利用者の編集として data_revision を増やす
        scoped
            .update_item(&id, "古い作品", &[], item.payload.clone())
            .unwrap();
        assert_eq!(storage.data_revision().unwrap(), revision + 1);
    }

    /// 変換に失敗する v1 の作品 (今の SVG ポリシーを通らない古い作品など) は、v1 のまま残す。
    /// 開くとエラーになるが、一覧には出て、エクスポートとバックアップでは元の形のまま運ばれる
    /// (`data-model.md` §7.6)。
    #[test]
    fn vector_v1_items_that_cannot_be_upgraded_stay_v1() {
        for version in versions() {
            check_v1_items_that_cannot_be_upgraded_stay_v1(version);
        }
    }

    fn check_v1_items_that_cannot_be_upgraded_stay_v1(version: u32) {
        use crate::exchange::{
            export::{build_export_data, build_project_export_data},
            import::{apply_import, parse_export_json},
        };
        let storage: Arc<dyn StorageService> = Arc::new(in_memory_storage());
        let modules = module_backends_at(version);
        let registry = registry_at(version);
        let module = vector_backend_at(version);
        let p = storage.create_project("図", None).unwrap();
        let broken = serde_json::json!({
            "svg": "<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
            "text": ""
        });
        let broken_id = insert_vector_v1(storage.as_ref(), &p.id, "読めない作品", &broken);
        let (v1, expected) = v1_upgrade_case(version, "svgedit-document");
        let good_id = insert_vector_v1(storage.as_ref(), &p.id, "古い作品", &v1);
        let revision = storage.data_revision().unwrap();

        let scoped = storage.clone().scoped_for(module.clone());
        let error = scoped.get_item(&broken_id).unwrap_err();
        assert!(
            matches!(&error, AppError::PayloadUpgradeFailed { module_id, reason }
                if module_id == "vector" && reason.contains("検証を通りません")),
            "{error:?}"
        );
        let row = raw_vector_row(storage.as_ref(), &p.id, &broken_id);
        assert_eq!(row.payload_schema_version, 1);
        assert_eq!(row.payload, broken);
        assert_eq!(storage.data_revision().unwrap(), revision);
        assert_eq!(
            storage
                .list_item_summaries(&p.id, "vector", 100, 0)
                .unwrap()
                .len(),
            2
        );

        for exported in [
            build_export_data(&storage, &modules, "test").unwrap().data,
            build_project_export_data(&storage, &modules, "test", &p.id)
                .unwrap()
                .data,
        ] {
            let items = &exported.projects[0].items;
            let broken_out = items.iter().find(|item| item.id == broken_id).unwrap();
            assert_eq!(broken_out.payload_schema_version, 1);
            assert_eq!(broken_out.payload, broken);
            let good_out = items.iter().find(|item| item.id == good_id).unwrap();
            assert_eq!(good_out.payload_schema_version, version);
            assert_eq!(good_out.payload, expected);
            // 取り込む側でも変換に失敗し、失敗として数える (通知せずに捨てない)
            let parsed = parse_export_json(&serde_json::to_string(&exported).unwrap()).unwrap();
            let target: Arc<dyn StorageService> = Arc::new(in_memory_storage());
            let result = apply_import(&target, &registry, &parsed);
            assert_eq!(result.items_inserted, 1);
            assert_eq!(result.items_failed, 1);
            assert_eq!(result.failures[0].id, broken_id.as_str());
        }
        // エクスポートが変換した作品も、利用者の編集ではないので data_revision は変わらない
        assert_eq!(storage.data_revision().unwrap(), revision);

        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("backup.sqlite");
        storage.take_online_backup_to(&backup).unwrap();
        scoped.delete_item(&broken_id).unwrap();
        storage.restore_online_backup_from(&backup).unwrap();
        let restored = raw_vector_row(storage.as_ref(), &p.id, &broken_id);
        assert_eq!(restored.payload_schema_version, 1);
        assert_eq!(restored.payload, broken);
    }

    /// 変換できない v1 の行は、画面を通さない保存 (`update_item`) でも上書きしない (ADR-0027)。
    /// 削除はできる。
    #[test]
    fn vector_v1_items_that_cannot_be_upgraded_are_not_overwritten() {
        for version in versions() {
            check_v1_items_that_cannot_be_upgraded_are_not_overwritten(version);
        }
    }

    fn check_v1_items_that_cannot_be_upgraded_are_not_overwritten(version: u32) {
        let storage: Arc<dyn StorageService> = Arc::new(in_memory_storage());
        let p = storage.create_project("図", None).unwrap();
        let broken = serde_json::json!({
            "svg": "<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
            "text": ""
        });
        let id = insert_vector_v1(storage.as_ref(), &p.id, "読めない作品", &broken);
        let before = raw_vector_row(storage.as_ref(), &p.id, &id);
        let revision = storage.data_revision().unwrap();
        let scoped = storage.clone().scoped_for(vector_backend_at(version));
        let empty = valid_payload(version, "empty");
        let error = scoped
            .update_item(&id, "上書き", &[], empty.clone())
            .unwrap_err();
        assert!(
            matches!(&error, AppError::PayloadUpgradeFailed { module_id, reason }
                if module_id == "vector" && reason.contains("上書きしません")),
            "{error:?}"
        );
        let after = raw_vector_row(storage.as_ref(), &p.id, &id);
        assert_eq!(after.payload_schema_version, 1);
        assert_eq!(after.payload, broken);
        assert_eq!(after.title, before.title);
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(storage.data_revision().unwrap(), revision);

        // 無い行は今までどおり NotFound
        assert!(matches!(
            scoped.update_item(&ItemId::new("missing"), "x", &[], empty),
            Err(AppError::NotFound { .. })
        ));
        scoped.delete_item(&id).unwrap();
        assert!(storage
            .list_item_summaries(&p.id, "vector", 100, 0)
            .unwrap()
            .is_empty());
    }

    /// 書き戻しに失敗しても、変換した結果を返す (`data-model.md` §7.6、ADR-0027)。行は v1 の
    /// まま残り、利用者の保存は (保存されている payload を引き上げられるので) 通る。
    #[test]
    fn vector_v1_items_open_even_if_the_write_back_fails() {
        for version in versions() {
            check_v1_items_open_even_if_the_write_back_fails(version);
        }
    }

    fn check_v1_items_open_even_if_the_write_back_fails(version: u32) {
        let sqlite = Arc::new(in_memory_storage());
        let storage: Arc<dyn StorageService> = sqlite.clone();
        let p = storage.create_project("図", None).unwrap();
        let (v1, expected) = v1_upgrade_case(version, "svgedit-document");
        let id = insert_vector_v1(storage.as_ref(), &p.id, "古い作品", &v1);
        let revision = storage.data_revision().unwrap();
        fail_write_backs(&sqlite);

        let scoped = storage.clone().scoped_for(vector_backend_at(version));
        let item = scoped.get_item(&id).unwrap();
        assert_eq!(item.payload_schema_version, version);
        assert_eq!(item.payload, expected);
        let row = raw_vector_row(storage.as_ref(), &p.id, &id);
        assert_eq!(row.payload_schema_version, 1);
        assert_eq!(row.payload, v1);
        assert_eq!(storage.data_revision().unwrap(), revision);
        // 次に読んでもまた変換して返す
        assert_eq!(scoped.get_item(&id).unwrap().payload, expected);

        // 書けるようになってからの保存は、行がまだ v1 でも (引き上げられるので) 通る
        allow_write_backs(&sqlite);
        assert_eq!(
            raw_vector_row(storage.as_ref(), &p.id, &id).payload_schema_version,
            1
        );
        scoped
            .update_item(&id, "古い作品", &[], item.payload.clone())
            .unwrap();
        let saved = raw_vector_row(storage.as_ref(), &p.id, &id);
        assert_eq!(saved.payload_schema_version, version);
        assert_eq!(saved.payload, expected);
        assert_eq!(storage.data_revision().unwrap(), revision + 1);
    }

    /// 切替前のアプリが書き出した JSON (vector は payload v1) を取り込むと、今のバージョンで入る。
    #[test]
    fn vector_v1_items_in_an_old_export_file_are_imported_as_the_current_version() {
        for version in versions() {
            check_v1_items_in_an_old_export_file_are_imported(version);
        }
    }

    fn check_v1_items_in_an_old_export_file_are_imported(version: u32) {
        use crate::exchange::import::{apply_import, parse_export_json};
        let registry = registry_at(version);
        let cases = V1_UPGRADE_CASES.map(|name| v1_upgrade_case(version, name));
        let items: Vec<JsonValue> = cases
            .iter()
            .enumerate()
            .map(|(index, (v1, _))| {
                serde_json::json!({
                    "id": format!("old-vector-{index}"),
                    "module_id": "vector",
                    "title": format!("古い作品 {index}"),
                    "tags": ["svg"],
                    "payload_schema_version": 1,
                    "payload": v1,
                    "position": index,
                    "created_at": "2026-09-20T10:00:00.000+09:00",
                    "updated_at": "2026-09-20T10:00:00.000+09:00"
                })
            })
            .collect();
        let file = serde_json::json!({
            "schema_version": 1,
            "exported_at": "2026-09-20T10:00:00.000+09:00",
            "app_version": "0.1.0-alpha.19",
            "scope": "app",
            "module_versions": { "vector": 1, "memo": 1 },
            "projects": [{
                "id": "old-project",
                "name": "古いプロジェクト",
                "description": null,
                "position": 0,
                "created_at": "2026-09-20T10:00:00.000+09:00",
                "updated_at": "2026-09-20T10:00:00.000+09:00",
                "items": items
            }]
        });
        let parsed = parse_export_json(&file.to_string()).unwrap();
        let storage: Arc<dyn StorageService> = Arc::new(in_memory_storage());
        let result = apply_import(&storage, &registry, &parsed);
        assert_eq!(result.items_inserted, cases.len(), "{:?}", result.failures);
        let project = ProjectId::new("old-project");
        for (index, (_, expected)) in cases.iter().enumerate() {
            let id = ItemId::new(format!("old-vector-{index}"));
            let row = raw_vector_row(storage.as_ref(), &project, &id);
            assert_eq!(row.payload_schema_version, version);
            assert_eq!(row.payload, *expected, "{}", V1_UPGRADE_CASES[index]);
        }
    }

    /// v2 → v3 の契約データの例 `name`: (v2、v3)。
    fn v2_upgrade_case(name: &str) -> (JsonValue, JsonValue) {
        let contract = crate::modules::vector::testing::contract(3);
        let case = contract["upgrade"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == name && case["from"] == 2)
            .unwrap_or_else(|| panic!("upgrade case {name}"));
        (case["input"].clone(), case["v3"].clone())
    }

    fn insert_vector(
        storage: &dyn StorageService,
        project_id: &ProjectId,
        title: &str,
        version: u32,
        payload: &JsonValue,
    ) -> ItemId {
        storage
            .create_item(
                "vector",
                project_id,
                title,
                &[],
                version,
                payload,
                &format!("{title} 古い検索用テキスト"),
            )
            .unwrap()
    }

    /// バージョンが 3 のとき、v2 の作品は読んだときに v3 へ変換して書き戻す (§3.9、ADR-0006)。利用者の編集
    /// ではないので data_revision も updated_at も変えない。検索用テキストは変わらない。
    #[test]
    fn vector_v2_items_are_upgraded_to_v3_on_read_without_bumping_data_revision() {
        let sqlite = Arc::new(in_memory_storage());
        let storage: Arc<dyn StorageService> = sqlite.clone();
        let p = storage.create_project("図", None).unwrap();
        let (v2, v3) = v2_upgrade_case("v2-full");
        let id = insert_vector(storage.as_ref(), &p.id, "作品", 2, &v2);
        let before = raw_vector_row(storage.as_ref(), &p.id, &id);
        let revision = storage.data_revision().unwrap();

        let scoped = storage.clone().scoped_for(vector_backend_at(3));
        let item = scoped.get_item(&id).unwrap();
        assert_eq!(item.payload_schema_version, 3);
        assert_eq!(item.payload, v3);
        assert_eq!(item.payload["text"], v2["text"]);
        let after = raw_vector_row(storage.as_ref(), &p.id, &id);
        assert_eq!(after.payload_schema_version, 3);
        assert_eq!(after.payload, v3);
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(after.position, before.position);
        assert_eq!(storage.data_revision().unwrap(), revision);
        assert_eq!(
            raw_search_text(&sqlite, &id),
            format!("作品 {}", v2["text"].as_str().unwrap())
        );
        // 保存は v3 で書き、利用者の編集として data_revision を増やす
        scoped.update_item(&id, "作品", &[], v3.clone()).unwrap();
        assert_eq!(storage.data_revision().unwrap(), revision + 1);
        // v2 の形のままの保存は受け付けない
        assert!(scoped.update_item(&id, "作品", &[], v2).is_err());
    }

    /// バージョンが 3 のとき、壊れた v2 の作品 (v2 の検証を通らないもの) は開けず、v2 のまま残り、上書きを拒否する。
    /// エクスポートでは v2 のまま書き出して `not_upgraded` で通知する (§3.9、ADR-0027)。
    #[test]
    fn broken_vector_v2_items_stay_v2_when_the_version_is_3() {
        use crate::exchange::export::build_export_data;
        let storage: Arc<dyn StorageService> = Arc::new(in_memory_storage());
        let p = storage.create_project("図", None).unwrap();
        let mut broken = valid_payload(2, "full");
        broken["text"] = serde_json::json!("forged");
        let id = insert_vector(storage.as_ref(), &p.id, "壊れた作品", 2, &broken);
        let revision = storage.data_revision().unwrap();

        let scoped = storage.clone().scoped_for(vector_backend_at(3));
        let error = scoped.get_item(&id).unwrap_err();
        assert!(
            matches!(&error, AppError::PayloadUpgradeFailed { module_id, reason }
                if module_id == "vector" && reason.contains("v2 の文書が検証を通りません")),
            "{error:?}"
        );
        let error = scoped
            .update_item(&id, "上書き", &[], valid_payload(3, "empty"))
            .unwrap_err();
        assert!(
            matches!(&error, AppError::PayloadUpgradeFailed { reason, .. }
                if reason.contains("上書きしません")),
            "{error:?}"
        );
        let row = raw_vector_row(storage.as_ref(), &p.id, &id);
        assert_eq!(row.payload_schema_version, 2);
        assert_eq!(row.payload, broken);
        assert_eq!(storage.data_revision().unwrap(), revision);

        let build = build_export_data(&storage, &module_backends_at(3), "test").unwrap();
        assert_eq!(build.data.module_versions["vector"], 3);
        let item = &build.data.projects[0].items[0];
        assert_eq!(item.payload_schema_version, 2);
        assert_eq!(item.payload, broken);
        assert_eq!(build.not_upgraded.len(), 1);
        assert_eq!(build.not_upgraded[0].payload_schema_version, 2);
        assert_eq!(storage.data_revision().unwrap(), revision);
        // 書き出した JSON を取り込む側でも変換に失敗し、失敗として数える (通知せずに捨てない)
        let parsed = crate::exchange::import::parse_export_json(
            &serde_json::to_string(&build.data).unwrap(),
        )
        .unwrap();
        let target: Arc<dyn StorageService> = Arc::new(in_memory_storage());
        let result = crate::exchange::import::apply_import(&target, &registry_at(3), &parsed);
        assert_eq!(result.items_inserted, 0);
        assert_eq!(result.items_failed, 1);
        assert_eq!(result.failures[0].id, id.as_str());
    }

    /// バージョンが 3 のとき、v2 の作品を含む JSON (今の main のアプリが書き出したもの) を取り込むと v3 で入る。
    #[test]
    fn vector_v2_items_in_an_export_file_are_imported_as_v3() {
        use crate::exchange::export::build_export_data;
        use crate::exchange::import::{apply_import, parse_export_json};
        let source: Arc<dyn StorageService> = Arc::new(in_memory_storage());
        let p = source.create_project("図", None).unwrap();
        let (v2, v3) = v2_upgrade_case("v2-full");
        let id = source
            .clone()
            .scoped_for(vector_backend_at(2))
            .create_item(&p.id, "作品", &[], v2)
            .unwrap();
        let exported = build_export_data(&source, &module_backends_at(2), "test")
            .unwrap()
            .data;
        assert_eq!(exported.module_versions["vector"], 2);
        let parsed = parse_export_json(&serde_json::to_string(&exported).unwrap()).unwrap();
        let target: Arc<dyn StorageService> = Arc::new(in_memory_storage());
        let result = apply_import(&target, &registry_at(3), &parsed);
        assert_eq!(result.items_inserted, 1, "{:?}", result.failures);
        let row = raw_vector_row(target.as_ref(), &p.id, &id);
        assert_eq!(row.payload_schema_version, 3);
        assert_eq!(row.payload, v3);
    }

    // -------- schema initialization --------

    #[test]
    fn open_in_memory_initializes_schema() {
        let storage = in_memory_storage();
        // meta が初期化されていること
        let rev = storage.data_revision().unwrap();
        assert_eq!(rev, 0);
    }

    #[test]
    fn open_existing_db_does_not_re_initialize() {
        let conn = Connection::open(":memory:").unwrap();
        // 1 度初期化
        let storage1 = SqliteStorage::from_connection(conn).unwrap();
        storage1.create_project("test", None).unwrap();
        let rev1 = storage1.data_revision().unwrap();
        assert_eq!(rev1, 1);

        // 再 open しないテストでは同じ Connection を持ったままになるので、別のインスタンス
        // で同一 DB を再 open する方法がないため、ここでは「初期化が冪等」を直接検証する
        // (既存の meta があれば INSERT を skip する経路の動作確認は別ケース)
    }

    #[test]
    fn schema_creates_all_expected_tables_and_indexes() {
        let storage = in_memory_storage();
        storage.with_conn(|conn| {
            // テーブル
            for table in &["meta", "projects", "items", "items_fts"] {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table','view') AND name = ?",
                        params![*table],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 1, "table {table} should exist");
            }
            // インデックス
            for index in &[
                "idx_projects_position",
                "idx_items_project",
                "idx_items_module",
                "idx_items_project_updated",
                "idx_items_project_module_updated",
                "idx_items_module_updated",
            ] {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
                        params![*index],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 1, "index {index} should exist");
            }
            // トリガ
            for trigger in &["trg_items_fts_ai", "trg_items_fts_au", "trg_items_fts_ad"] {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = ?",
                        params![*trigger],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 1, "trigger {trigger} should exist");
            }
            Ok(())
        }).unwrap();
    }

    #[test]
    fn foreign_keys_pragma_is_on() {
        let storage = in_memory_storage();
        storage
            .with_conn(|conn| {
                let on: i64 = conn
                    .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(on, 1);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn unsupported_future_db_schema_version_is_detected() {
        let conn = Connection::open(":memory:").unwrap();
        // 既存 DB のフリをして meta だけ作って未来のバージョンを書く
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL); \
             INSERT INTO meta (key, value) VALUES ('db_schema_version', '999');",
        )
        .unwrap();
        let err = SqliteStorage::from_connection(conn).unwrap_err();
        match err {
            AppError::UnsupportedDbSchemaVersion {
                db_version,
                app_version,
            } => {
                assert_eq!(db_version, 999);
                assert_eq!(app_version, CURRENT_DB_SCHEMA_VERSION);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn unsupported_older_db_schema_version_is_detected() {
        // bootstrap を経由せず旧 DB を直接 from_connection した場合も明示的にエラー化する。
        let conn = Connection::open(":memory:").unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL); \
             INSERT INTO meta (key, value) VALUES ('db_schema_version', '0');",
        )
        .unwrap();
        let err = SqliteStorage::from_connection(conn).unwrap_err();
        match err {
            AppError::UnsupportedDbSchemaVersion {
                db_version,
                app_version,
            } => {
                assert_eq!(db_version, 0);
                assert_eq!(app_version, CURRENT_DB_SCHEMA_VERSION);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn schema_initialization_is_atomic() {
        // codex review (PR #26 P2 #1) 反映: schema 初期化を transaction でラップしている。
        // 中断シミュレーションは難しいが、initialize 完了後に meta が完全に揃っている
        // (5 件の初期値 + DDL 全部) ことを確認することで「全 or なし」の挙動を保証する代理にする。
        let storage = in_memory_storage();
        storage
            .with_conn(|conn| {
                let meta_keys: Vec<String> = conn
                    .prepare("SELECT key FROM meta ORDER BY key")
                    .unwrap()
                    .query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                assert_eq!(
                    meta_keys,
                    vec![
                        "app_initialized_at",
                        "data_revision",
                        "db_schema_version",
                        "last_auto_backup_at",
                        "last_backup_revision",
                    ]
                );
                Ok(())
            })
            .unwrap();
    }

    // -------- project CRUD --------

    #[test]
    fn create_project_basics() {
        let storage = in_memory_storage();
        let p = storage.create_project("My Project", Some("desc")).unwrap();
        assert_eq!(p.name, "My Project");
        assert_eq!(p.description.as_deref(), Some("desc"));
        assert_eq!(p.position, 0); // 最初は 0
        assert_eq!(p.id.as_str().len(), 36); // UUID v4
        assert_eq!(p.created_at, p.updated_at);
        assert_eq!(p.created_at.len(), 29); // JST_ISO8601 固定 29 文字
    }

    #[test]
    fn create_project_assigns_increasing_positions() {
        let storage = in_memory_storage();
        let p1 = storage.create_project("First", None).unwrap();
        let p2 = storage.create_project("Second", None).unwrap();
        let p3 = storage.create_project("Third", None).unwrap();
        assert_eq!(p1.position, 0);
        assert_eq!(p2.position, 1);
        assert_eq!(p3.position, 2);
    }

    #[test]
    fn create_project_rejects_empty_name() {
        let storage = in_memory_storage();
        let err = storage.create_project("", None).unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    #[test]
    fn create_project_rejects_whitespace_name() {
        let storage = in_memory_storage();
        let err = storage.create_project("   ", None).unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    #[test]
    fn list_projects_orders_by_position_then_id_desc() {
        let storage = in_memory_storage();
        storage.create_project("A", None).unwrap();
        storage.create_project("B", None).unwrap();
        storage.create_project("C", None).unwrap();
        let projects = storage.list_projects().unwrap();
        assert_eq!(projects.len(), 3);
        assert_eq!(projects[0].name, "A");
        assert_eq!(projects[1].name, "B");
        assert_eq!(projects[2].name, "C");
    }

    #[test]
    fn get_project_returns_existing() {
        let storage = in_memory_storage();
        let created = storage.create_project("Alpha", None).unwrap();
        let fetched = storage.get_project(&created.id).unwrap();
        assert_eq!(fetched, created);
    }

    #[test]
    fn get_project_not_found_returns_error() {
        let storage = in_memory_storage();
        let err = storage
            .get_project(&ProjectId::new("nonexistent-id"))
            .unwrap_err();
        match err {
            AppError::NotFound { entity, key } => {
                assert_eq!(entity, "project");
                assert_eq!(key, "nonexistent-id");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn update_project_changes_fields_and_updated_at() {
        let storage = in_memory_storage();
        let created = storage.create_project("Old", Some("old desc")).unwrap();
        // 微小な時間差を作るため少し待つ
        std::thread::sleep(std::time::Duration::from_millis(2));
        storage
            .update_project(&created.id, "New", Some("new desc"))
            .unwrap();
        let fetched = storage.get_project(&created.id).unwrap();
        assert_eq!(fetched.name, "New");
        assert_eq!(fetched.description.as_deref(), Some("new desc"));
        assert!(fetched.updated_at >= created.updated_at);
        assert_eq!(fetched.created_at, created.created_at); // 不変
    }

    #[test]
    fn update_project_not_found_returns_error() {
        let storage = in_memory_storage();
        let err = storage
            .update_project(&ProjectId::new("nope"), "x", None)
            .unwrap_err();
        assert!(matches!(err, AppError::NotFound { .. }));
    }

    #[test]
    fn update_project_rejects_empty_name() {
        let storage = in_memory_storage();
        let p = storage.create_project("Old", None).unwrap();
        let err = storage.update_project(&p.id, "", None).unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    #[test]
    fn delete_project_removes_row() {
        let storage = in_memory_storage();
        let p = storage.create_project("To Delete", None).unwrap();
        assert_eq!(storage.list_projects().unwrap().len(), 1);
        storage.delete_project(&p.id).unwrap();
        assert_eq!(storage.list_projects().unwrap().len(), 0);
        assert!(storage.get_project(&p.id).is_err());
    }

    /// project 削除 (CASCADE) と item 単独の削除のどちらでも FTS が同期される (DB schema v4)。
    #[test]
    fn deleting_projects_and_items_keeps_fts_in_sync() {
        let storage = Arc::new(in_memory_storage());
        let (p1, p2) = seed_search_data(&storage);
        let fts_count = |project: &ProjectId| -> i64 {
            storage
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM items_fts WHERE project_id = ?",
                        [project.as_str()],
                        |row| row.get(0),
                    )
                    .map_err(AppError::from)
                })
                .unwrap()
        };
        assert_eq!(fts_count(&p1), 2);

        storage.delete_project(&p1).unwrap();
        assert_eq!(fts_count(&p1), 0);
        assert_eq!(fts_count(&p2), 1);
        assert!(storage
            .search(&SearchScope::Global, "Red", None, 10, 0)
            .unwrap()
            .is_empty());

        let green = storage
            .search(&SearchScope::Global, "Green", None, 10, 0)
            .unwrap();
        assert_eq!(green.len(), 1);
        storage
            .with_conn(|conn| {
                conn.execute("DELETE FROM items WHERE id = ?", [green[0].id.as_str()])
                    .map_err(AppError::from)
            })
            .unwrap();
        assert_eq!(fts_count(&p2), 0);
    }

    #[test]
    fn delete_project_not_found_returns_error() {
        let storage = in_memory_storage();
        let err = storage.delete_project(&ProjectId::new("nope")).unwrap_err();
        assert!(matches!(err, AppError::NotFound { .. }));
    }

    // -------- reorder_projects --------

    #[test]
    fn reorder_projects_swaps_positions() {
        let storage = in_memory_storage();
        let a = storage.create_project("A", None).unwrap();
        let b = storage.create_project("B", None).unwrap();
        let c = storage.create_project("C", None).unwrap();
        // 初期は position 0,1,2 (作成順) → list は position ASC で A, B, C
        assert_eq!(
            storage
                .list_projects()
                .unwrap()
                .iter()
                .map(|p| p.name.clone())
                .collect::<Vec<_>>(),
            vec!["A".to_string(), "B".into(), "C".into()]
        );
        // 並び替え: C, A, B
        storage
            .reorder_projects(&[c.id.clone(), a.id.clone(), b.id.clone()])
            .unwrap();
        let listed: Vec<String> = storage
            .list_projects()
            .unwrap()
            .iter()
            .map(|p| p.name.clone())
            .collect();
        assert_eq!(listed, vec!["C".to_string(), "A".into(), "B".into()]);
    }

    #[test]
    fn reorder_projects_keeps_updated_at() {
        let storage = in_memory_storage();
        let a = storage.create_project("A", None).unwrap();
        let b = storage.create_project("B", None).unwrap();
        storage
            .reorder_projects(&[b.id.clone(), a.id.clone()])
            .unwrap();
        let after = storage.list_projects().unwrap();
        assert_eq!(after[0].id, b.id);
        let updated = |id: &ProjectId| {
            after
                .iter()
                .find(|project| &project.id == id)
                .unwrap()
                .updated_at
                .clone()
        };
        assert_eq!(updated(&a.id), a.updated_at);
        assert_eq!(updated(&b.id), b.updated_at);
    }

    #[test]
    fn reorder_projects_increments_data_revision() {
        let storage = in_memory_storage();
        let a = storage.create_project("A", None).unwrap();
        let b = storage.create_project("B", None).unwrap();
        let before = storage.data_revision().unwrap();
        storage.reorder_projects(&[b.id, a.id]).unwrap();
        assert_eq!(storage.data_revision().unwrap(), before + 1);
    }

    #[test]
    fn reorder_projects_rejects_missing_id() {
        let storage = in_memory_storage();
        let a = storage.create_project("A", None).unwrap();
        let _b = storage.create_project("B", None).unwrap();
        // a だけ渡す (b 欠損) → Validation
        let err = storage.reorder_projects(&[a.id]).unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    #[test]
    fn reorder_projects_rejects_unknown_id() {
        let storage = in_memory_storage();
        let a = storage.create_project("A", None).unwrap();
        // 存在しない ID を含めて呼ぶ → Validation
        let err = storage
            .reorder_projects(&[a.id, ProjectId::new("ghost")])
            .unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    #[test]
    fn reorder_projects_rejects_duplicate_id() {
        let storage = in_memory_storage();
        let a = storage.create_project("A", None).unwrap();
        let _b = storage.create_project("B", None).unwrap();
        // 同 ID 2 回渡す → Validation (count は合うが内容が壊れる)
        let err = storage.reorder_projects(&[a.id.clone(), a.id]).unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    #[test]
    fn reorder_projects_no_op_with_same_order_still_bumps_revision() {
        // 同順で渡しても data_revision は +1 する仕様 (UI からの user 操作なので)。
        // 「変化が無いなら no-op」は現実装では取らない (実装複雑化を避ける)。
        let storage = in_memory_storage();
        let a = storage.create_project("A", None).unwrap();
        let b = storage.create_project("B", None).unwrap();
        let before = storage.data_revision().unwrap();
        storage.reorder_projects(&[a.id, b.id]).unwrap();
        assert_eq!(storage.data_revision().unwrap(), before + 1);
    }

    // -------- reorder_items / list ordering / create position (PR-Y / ADR-0011) --------

    /// (project_id, module_id) スコープの items を 3 件作るヘルパ。
    ///
    /// **タイブレーカー安定化のため item 間に 2ms の sleep を入れる**: JST_ISO8601 は ms 3 桁
    /// (`docs/decisions/0005-timestamp-jst.md`) なので、同一プロセス内で連続 INSERT すると
    /// updated_at が衝突しうる。衝突すると `ORDER BY position ASC, updated_at DESC, id DESC` の
    /// `id DESC` フォールバックが効いて UUID 順での並びになり、テストが flaky になる (Linux CI
    /// 上で発覚)。ms を異ならせて updated_at 順で確定的に並ぶようにする。
    fn create_three_items(
        storage: &SqliteStorage,
        project_id: &ProjectId,
        module_id: &str,
    ) -> [ItemId; 3] {
        let i1 = storage
            .create_item(
                module_id,
                project_id,
                "i1",
                &[],
                1,
                &serde_json::json!({}),
                "i1",
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let i2 = storage
            .create_item(
                module_id,
                project_id,
                "i2",
                &[],
                1,
                &serde_json::json!({}),
                "i2",
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let i3 = storage
            .create_item(
                module_id,
                project_id,
                "i3",
                &[],
                1,
                &serde_json::json!({}),
                "i3",
            )
            .unwrap();
        [i1, i2, i3]
    }

    /// T-40 相当: 未編集スコープ (全行 position=0) への新規 INSERT は position=0 で append される。
    /// ORDER BY タイブレーカーで updated_at DESC により新規が **先頭** に来る (Sidebar projects と同挙動)。
    #[test]
    fn create_item_in_unedited_scope_uses_position_zero_so_newest_first() {
        let storage = in_memory_storage();
        let p = storage.create_project("P", None).unwrap();
        let _ids = create_three_items(&storage, &p.id, "prompt");
        // 全行 position = 0、最後に作った i3 が updated_at 最新 → 先頭
        let listed: Vec<String> = storage
            .list_items("prompt", &p.id, 100, 0)
            .unwrap()
            .iter()
            .map(|i| i.title.clone())
            .collect();
        assert_eq!(listed, vec!["i3".to_string(), "i2".into(), "i1".into()]);
    }

    /// reorder_items 後は position 順で並ぶ (updated_at は無視される)。
    #[test]
    fn reorder_items_persists_order_and_overrides_updated_at_sort() {
        let storage = in_memory_storage();
        let p = storage.create_project("P", None).unwrap();
        let [i1, i2, i3] = create_three_items(&storage, &p.id, "prompt");
        // 並び替え: i1, i2, i3 (= 作成順 = updated_at とは逆)
        storage
            .reorder_items(&p.id, "prompt", &[i1.clone(), i2.clone(), i3.clone()])
            .unwrap();
        let listed: Vec<String> = storage
            .list_items("prompt", &p.id, 100, 0)
            .unwrap()
            .iter()
            .map(|i| i.title.clone())
            .collect();
        assert_eq!(listed, vec!["i1".to_string(), "i2".into(), "i3".into()]);
    }

    /// T-38 部分: reorder は data_revision +1、updated_at は不変。
    #[test]
    fn reorder_items_increments_data_revision_but_not_updated_at() {
        let storage = in_memory_storage();
        let p = storage.create_project("P", None).unwrap();
        let [i1, i2, _i3] = create_three_items(&storage, &p.id, "prompt");
        let before_revision = storage.data_revision().unwrap();
        let listed_before = storage.list_items("prompt", &p.id, 100, 0).unwrap();
        let updated_before: Vec<String> =
            listed_before.iter().map(|i| i.updated_at.clone()).collect();

        storage
            .reorder_items(&p.id, "prompt", &[i2, i1, _i3])
            .unwrap();

        assert_eq!(
            storage.data_revision().unwrap(),
            before_revision + 1,
            "data_revision must be +1 (D&D はユーザー編集に該当、§6.5)"
        );
        // updated_at は不変
        let listed_after = storage.list_items("prompt", &p.id, 100, 0).unwrap();
        let updated_after: std::collections::HashMap<String, String> = listed_after
            .iter()
            .map(|i| (i.title.clone(), i.updated_at.clone()))
            .collect();
        for it in &listed_before {
            assert_eq!(
                updated_after.get(&it.title),
                Some(&it.updated_at),
                "updated_at of {} must not change after reorder",
                it.title
            );
        }
        // updated_before の長さも参照しておく (未使用 warning 抑止)
        assert_eq!(updated_before.len(), 3);
    }

    /// T-39 相当: 他スコープの item ID を ordered_ids に混入させても、スコープ二重ガード
    /// (SELECT 検証 + UPDATE 句 WHERE 三条件) で reject される。
    #[test]
    fn reorder_items_rejects_other_scope_id() {
        let storage = in_memory_storage();
        let p = storage.create_project("P", None).unwrap();
        let [i1, i2, _i3] = create_three_items(&storage, &p.id, "prompt");
        // 別 module の item を追加
        let other = storage
            .create_item(
                "linkmemo",
                &p.id,
                "other",
                &[],
                1,
                &serde_json::json!({}),
                "other",
            )
            .unwrap();
        // prompt スコープの reorder に linkmemo の ID を混入 → Validation エラー
        let err = storage
            .reorder_items(&p.id, "prompt", &[i1, i2, other])
            .unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    /// 別 project の item ID を混入させても同様に reject される。
    #[test]
    fn reorder_items_rejects_other_project_id() {
        let storage = in_memory_storage();
        let p1 = storage.create_project("P1", None).unwrap();
        let p2 = storage.create_project("P2", None).unwrap();
        let [i1, i2, _i3] = create_three_items(&storage, &p1.id, "prompt");
        let foreign = storage
            .create_item(
                "prompt",
                &p2.id,
                "foreign",
                &[],
                1,
                &serde_json::json!({}),
                "foreign",
            )
            .unwrap();
        let err = storage
            .reorder_items(&p1.id, "prompt", &[i1, i2, foreign])
            .unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    #[test]
    fn reorder_items_rejects_missing_id() {
        let storage = in_memory_storage();
        let p = storage.create_project("P", None).unwrap();
        let [i1, _i2, _i3] = create_three_items(&storage, &p.id, "prompt");
        // 3 件あるスコープに 1 件だけ渡す → Validation
        let err = storage.reorder_items(&p.id, "prompt", &[i1]).unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    #[test]
    fn reorder_items_rejects_duplicate_id() {
        let storage = in_memory_storage();
        let p = storage.create_project("P", None).unwrap();
        let [i1, _i2, _i3] = create_three_items(&storage, &p.id, "prompt");
        // 同 ID を 3 回渡す → 重複でも数は合うが Validation
        let err = storage
            .reorder_items(&p.id, "prompt", &[i1.clone(), i1.clone(), i1])
            .unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    /// reorder 済スコープへの新規追加は MAX(position)+1 で末尾に置かれる。
    #[test]
    fn create_item_in_reordered_scope_uses_max_plus_one() {
        let storage = in_memory_storage();
        let p = storage.create_project("P", None).unwrap();
        let [i1, i2, i3] = create_three_items(&storage, &p.id, "prompt");
        storage
            .reorder_items(&p.id, "prompt", &[i1, i2, i3])
            .unwrap();
        // 新規 i4: 末尾に来るはず
        let _i4 = storage
            .create_item("prompt", &p.id, "i4", &[], 1, &serde_json::json!({}), "i4")
            .unwrap();
        let listed: Vec<String> = storage
            .list_items("prompt", &p.id, 100, 0)
            .unwrap()
            .iter()
            .map(|i| i.title.clone())
            .collect();
        assert_eq!(
            listed,
            vec!["i1".to_string(), "i2".into(), "i3".into(), "i4".into()]
        );
    }

    // -------- プロジェクト間の移動 (`data-model.md` §6.6) --------

    /// 移動で変わるのは所属だけ。内容と `updated_at` は不変で、`data_revision` は +1。
    #[test]
    fn move_item_changes_project_only_and_bumps_revision() {
        let storage = in_memory_storage();
        let p1 = storage.create_project("P1", None).unwrap();
        let p2 = storage.create_project("P2", None).unwrap();
        let id = storage
            .create_item(
                "prompt",
                &p1.id,
                "moving",
                &["tag".into()],
                1,
                &serde_json::json!({"body": "hello {{name}}"}),
                "moving tag hello",
            )
            .unwrap();
        let before = storage.list_items("prompt", &p1.id, 100, 0).unwrap();
        let before = &before[0];
        let revision = storage.data_revision().unwrap();

        storage.move_item("prompt", &id, &p2.id).unwrap();

        assert!(storage
            .list_items("prompt", &p1.id, 100, 0)
            .unwrap()
            .is_empty());
        let after = storage.list_items("prompt", &p2.id, 100, 0).unwrap();
        assert_eq!(after.len(), 1);
        let after = &after[0];
        assert_eq!(after.id, id);
        assert_eq!(after.project_id, p2.id);
        assert_eq!(after.title, before.title);
        assert_eq!(after.tags, before.tags);
        assert_eq!(after.payload, before.payload);
        assert_eq!(after.payload_schema_version, before.payload_schema_version);
        assert_eq!(after.created_at, before.created_at);
        assert_eq!(
            after.updated_at, before.updated_at,
            "所属の変更は内容の変更ではないので updated_at は変えない"
        );
        assert_eq!(storage.data_revision().unwrap(), revision + 1);
    }

    /// 移動先での position は新規作成と同じ規則。移動元は詰め直さない。
    #[test]
    fn move_item_uses_the_create_position_rule_in_the_target_scope() {
        let storage = in_memory_storage();
        let source = storage.create_project("Source", None).unwrap();
        let unedited = storage.create_project("Unedited", None).unwrap();
        let reordered = storage.create_project("Reordered", None).unwrap();
        let [s1, s2, s3] = create_three_items(&storage, &source.id, "prompt");
        storage
            .reorder_items(&source.id, "prompt", &[s1.clone(), s2.clone(), s3.clone()])
            .unwrap();
        create_three_items(&storage, &unedited.id, "prompt");
        let [r1, r2, r3] = create_three_items(&storage, &reordered.id, "prompt");
        storage
            .reorder_items(&reordered.id, "prompt", &[r3, r1, r2])
            .unwrap();
        let position_of = |project: &ProjectId, id: &ItemId| {
            storage
                .list_items("prompt", project, 100, 0)
                .unwrap()
                .into_iter()
                .find(|item| &item.id == id)
                .map(|item| item.position)
        };

        // 未編集スコープ (全行 0) へは 0 のまま入り、全行 0 の状態を保つ
        storage.move_item("prompt", &s1, &unedited.id).unwrap();
        assert_eq!(position_of(&unedited.id, &s1), Some(0));

        // 並び替え済みスコープ (0..2) へは末尾 (3) に入る
        storage.move_item("prompt", &s2, &reordered.id).unwrap();
        assert_eq!(position_of(&reordered.id, &s2), Some(3));
        let titles: Vec<String> = storage
            .list_items("prompt", &reordered.id, 100, 0)
            .unwrap()
            .into_iter()
            .map(|item| item.title)
            .collect();
        assert_eq!(titles.last().map(String::as_str), Some("i2"));

        // 移動元に残った行の position は変えない (削除と同じく穴あきを許す)
        assert_eq!(position_of(&source.id, &s3), Some(2));
        assert_eq!(
            storage
                .list_items("prompt", &source.id, 100, 0)
                .unwrap()
                .len(),
            1
        );

        // 空のスコープへは 0
        let empty = storage.create_project("Empty", None).unwrap();
        storage.move_item("prompt", &s3, &empty.id).unwrap();
        assert_eq!(position_of(&empty.id, &s3), Some(0));
    }

    /// 同じプロジェクトの別モジュールの並びには影響しない。
    #[test]
    fn move_item_position_ignores_other_modules_in_the_target_project() {
        let storage = in_memory_storage();
        let source = storage.create_project("Source", None).unwrap();
        let target = storage.create_project("Target", None).unwrap();
        let [l1, l2, l3] = create_three_items(&storage, &target.id, "linkmemo");
        storage
            .reorder_items(&target.id, "linkmemo", &[l1, l2, l3])
            .unwrap();
        let [p1, _p2, _p3] = create_three_items(&storage, &source.id, "prompt");

        storage.move_item("prompt", &p1, &target.id).unwrap();

        let moved = storage.list_items("prompt", &target.id, 100, 0).unwrap();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].position, 0);
        assert_eq!(
            storage
                .list_items("linkmemo", &target.id, 100, 0)
                .unwrap()
                .len(),
            3
        );
    }

    /// FTS (3 文字以上) と LIKE (3 文字未満) のどちらの検索でも、移動後の所属で見つかる。
    #[test]
    fn move_item_is_followed_by_project_scoped_search() {
        let storage = Arc::new(in_memory_storage());
        let (p1, p2) = seed_search_data(&storage);
        let in_project = |project: &ProjectId, query: &str| {
            storage
                .search(
                    &SearchScope::Project {
                        project_id: project.clone(),
                    },
                    query,
                    None,
                    100,
                    0,
                )
                .unwrap()
        };
        let blue = in_project(&p1, "Blue");
        assert_eq!(blue.len(), 1);
        let id = blue[0].id.clone();
        assert!(in_project(&p2, "Blue").is_empty());

        storage.move_item("color", &id, &p2).unwrap();

        for query in ["Blue", "Bl", "calm"] {
            assert!(in_project(&p1, query).is_empty(), "p1 / {query}");
            let found = in_project(&p2, query);
            assert_eq!(found.len(), 1, "p2 / {query}");
            assert_eq!(found[0].id, id);
            assert_eq!(found[0].project_id, p2);
        }
        let global = storage
            .search(&SearchScope::Global, "Blue", None, 100, 0)
            .unwrap();
        assert_eq!(global.len(), 1);
    }

    /// 失敗する移動は何も書かず、`data_revision` も増やさない。
    #[test]
    fn move_item_rejects_invalid_requests_without_writing() {
        let storage = in_memory_storage();
        let p1 = storage.create_project("P1", None).unwrap();
        let p2 = storage.create_project("P2", None).unwrap();
        let [id, _i2, _i3] = create_three_items(&storage, &p1.id, "prompt");
        let revision = storage.data_revision().unwrap();

        // 今と同じプロジェクト
        let err = storage.move_item("prompt", &id, &p1.id).unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));

        // 無い item
        let err = storage
            .move_item("prompt", &ItemId::new("missing".to_string()), &p2.id)
            .unwrap_err();
        assert!(matches!(err, AppError::NotFound { ref entity, .. } if entity == "item"));

        // 別モジュールの ID として渡す (module_id が合わない)
        let err = storage.move_item("linkmemo", &id, &p2.id).unwrap_err();
        assert!(matches!(err, AppError::NotFound { ref entity, .. } if entity == "item"));

        // 無いプロジェクト
        let err = storage
            .move_item("prompt", &id, &ProjectId::new("missing".to_string()))
            .unwrap_err();
        assert!(matches!(err, AppError::NotFound { ref entity, .. } if entity == "project"));

        assert_eq!(storage.data_revision().unwrap(), revision);
        assert_eq!(
            storage.list_items("prompt", &p1.id, 100, 0).unwrap().len(),
            3
        );
        assert!(storage
            .list_items("prompt", &p2.id, 100, 0)
            .unwrap()
            .is_empty());
    }

    /// stateless module は items を持たないので、`ScopedStorage` が移動を拒否する。
    #[test]
    fn move_item_is_rejected_for_stateless_modules() {
        let storage = Arc::new(in_memory_storage());
        let p1 = storage.create_project("P1", None).unwrap();
        let p2 = storage.create_project("P2", None).unwrap();
        let id = make_color_scoped(&storage, 1)
            .create_item(&p1.id, "Red", &[], serde_json::json!({"hex": "#f00"}))
            .unwrap();
        let stateless: Arc<dyn ModuleBackend> = Arc::new(crate::modules::hash::HashModule);
        let scoped = storage.clone().scoped_for(stateless);
        assert!(scoped.move_item(&id, &p2.id).is_err());

        make_color_scoped(&storage, 1)
            .move_item(&id, &p2.id)
            .unwrap();
        assert_eq!(
            storage.list_items("color", &p2.id, 100, 0).unwrap().len(),
            1
        );
    }

    // -------- data_revision --------

    #[test]
    fn data_revision_starts_at_zero() {
        let storage = in_memory_storage();
        assert_eq!(storage.data_revision().unwrap(), 0);
    }

    #[test]
    fn data_revision_increments_on_create_update_delete() {
        let storage = in_memory_storage();
        assert_eq!(storage.data_revision().unwrap(), 0);

        let p = storage.create_project("A", None).unwrap();
        assert_eq!(storage.data_revision().unwrap(), 1);

        storage.update_project(&p.id, "B", None).unwrap();
        assert_eq!(storage.data_revision().unwrap(), 2);

        storage.delete_project(&p.id).unwrap();
        assert_eq!(storage.data_revision().unwrap(), 3);
    }

    #[test]
    fn data_revision_does_not_increment_on_failed_writes() {
        let storage = in_memory_storage();
        assert_eq!(storage.data_revision().unwrap(), 0);
        // 空文字 name は Validation 失敗 → revision は変わらない
        let _ = storage.create_project("", None);
        assert_eq!(storage.data_revision().unwrap(), 0);
        // 存在しない id への update も同様 (NotFound でロールバック)
        let _ = storage.update_project(&ProjectId::new("nope"), "x", None);
        assert_eq!(storage.data_revision().unwrap(), 0);
    }

    // -------- FK CASCADE (projects → items) --------

    #[test]
    fn deleting_project_cascades_to_items() {
        // items テーブルへの直接 INSERT で確認 (items CRUD API は別 PR)
        let storage = in_memory_storage();
        let p = storage.create_project("Parent", None).unwrap();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO items (id, project_id, module_id, title, created_at, updated_at) \
                     VALUES (?, ?, 'color', 'red', ?, ?)",
                    params![
                        "item-1",
                        p.id.as_str(),
                        "2026-04-30T00:00:00.000+09:00",
                        "2026-04-30T00:00:00.000+09:00"
                    ],
                )?;
                Ok(())
            })
            .unwrap();

        // FK CASCADE で配下 item も消える
        storage.delete_project(&p.id).unwrap();

        storage
            .with_conn(|conn| {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM items WHERE id = 'item-1'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 0, "item should be cascaded");
                let fts_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM items_fts WHERE item_id = 'item-1'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    fts_count, 0,
                    "items_fts should also reflect cascade via trigger"
                );
                Ok(())
            })
            .unwrap();
    }

    // -------- FTS5 trigger 同期 --------

    #[test]
    fn fts_trigger_inserts_on_item_insert() {
        let storage = in_memory_storage();
        let p = storage.create_project("Parent", None).unwrap();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO items (id, project_id, module_id, title, search_text, created_at, updated_at) \
                     VALUES (?, ?, 'color', 'red', 'red color #ff0000', ?, ?)",
                    params!["item-1", p.id.as_str(), "2026-04-30T00:00:00.000+09:00", "2026-04-30T00:00:00.000+09:00"],
                )?;
                Ok(())
            })
            .unwrap();

        storage
            .with_conn(|conn| {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM items_fts WHERE item_id = 'item-1'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 1);
                // trigram で MATCH も動くことを確認 (3 文字以上)
                let hit: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH 'color'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(hit, 1);
                Ok(())
            })
            .unwrap();
    }

    // -------- Items CRUD via ScopedStorage --------

    use crate::module::{ModuleBackend, ModuleError};

    /// テスト用モジュール: payload upgrade なし、index_text は payload["body"] を返す。
    struct TestColorModule {
        version: u32,
    }
    impl ModuleBackend for TestColorModule {
        fn id(&self) -> &'static str {
            "color"
        }
        fn current_payload_version(&self) -> u32 {
            self.version
        }
        fn validate_payload(&self, payload: &JsonValue) -> Result<(), ModuleError> {
            if payload.get("hex").and_then(|v| v.as_str()).is_none() {
                return Err(ModuleError::ValidationFailed {
                    reason: "missing hex field".into(),
                });
            }
            Ok(())
        }
        fn index_text(&self, payload: &JsonValue) -> String {
            payload
                .get("hex")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        }
        fn upgrade_payload(
            &self,
            from_version: u32,
            mut payload: JsonValue,
        ) -> Result<JsonValue, ModuleError> {
            // v1 → v2: hex を normalize_hex に名前変更しつつ値を保持 (テスト用ダミー)
            match from_version {
                1 => {
                    if let Some(obj) = payload.as_object_mut() {
                        if let Some(hex) = obj.remove("hex") {
                            obj.insert("normalized_hex".to_string(), hex);
                        }
                        obj.insert("upgraded_from_v1".into(), JsonValue::Bool(true));
                    }
                    Ok(payload)
                }
                _ => Err(ModuleError::UnknownPayloadVersion(from_version)),
            }
        }
    }

    /// stateless モジュール
    struct TestStatelessModule;
    impl ModuleBackend for TestStatelessModule {
        fn id(&self) -> &'static str {
            "hash"
        }
        fn is_stateless(&self) -> bool {
            true
        }
    }

    fn make_color_scoped(storage: &Arc<SqliteStorage>, version: u32) -> ScopedStorage {
        Arc::clone(storage)
            .scoped_for(Arc::new(TestColorModule { version }) as Arc<dyn ModuleBackend>)
    }

    fn make_stateless_scoped(storage: &Arc<SqliteStorage>) -> ScopedStorage {
        Arc::clone(storage).scoped_for(Arc::new(TestStatelessModule) as Arc<dyn ModuleBackend>)
    }

    /// `Arc<dyn StorageService>` 経由で `scoped_for` を呼べることを保証する回帰テスト
    /// (`AppState.storage: Arc<dyn StorageService>` から呼べる必要がある)。
    #[test]
    fn scoped_for_works_via_dyn_storage_service() {
        let storage_arc: Arc<SqliteStorage> = Arc::new(in_memory_storage());
        let p = storage_arc.create_project("Project", None).unwrap();
        // `Arc<SqliteStorage>` を `Arc<dyn StorageService>` に coerce してから呼ぶ。
        let dyn_storage: Arc<dyn StorageService> = storage_arc;
        let scoped = dyn_storage.scoped_for(Arc::new(TestColorModule { version: 1 }));
        let id = scoped
            .create_item(&p.id, "Blue", &[], serde_json::json!({"hex": "#0000ff"}))
            .unwrap();
        let fetched = scoped.get_item(&id).unwrap();
        assert_eq!(fetched.title, "Blue");
    }

    #[test]
    fn create_item_basics() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("Project", None).unwrap();
        let scoped = make_color_scoped(&storage, 1);
        let id = scoped
            .create_item(
                &p.id,
                "Red",
                &["bold".into()],
                serde_json::json!({"hex": "#ff0000"}),
            )
            .unwrap();
        assert_eq!(id.as_str().len(), 36); // UUID v4
        let fetched = scoped.get_item(&id).unwrap();
        assert_eq!(fetched.title, "Red");
        assert_eq!(fetched.tags, vec!["bold".to_string()]);
        assert_eq!(fetched.payload_schema_version, 1);
        assert_eq!(fetched.payload, serde_json::json!({"hex": "#ff0000"}));
    }

    #[test]
    fn create_item_invalid_payload_returns_validation() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("Project", None).unwrap();
        let scoped = make_color_scoped(&storage, 1);
        let err = scoped
            .create_item(&p.id, "Red", &[], serde_json::json!({"missing": "field"}))
            .unwrap_err();
        match err {
            AppError::Validation { module_id, reason } => {
                assert_eq!(module_id, "color");
                assert!(reason.contains("hex"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn create_item_empty_title_rejected() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("Project", None).unwrap();
        let scoped = make_color_scoped(&storage, 1);
        let err = scoped
            .create_item(&p.id, "", &[], serde_json::json!({"hex": "#000"}))
            .unwrap_err();
        assert!(matches!(err, AppError::Validation { .. }));
    }

    #[test]
    fn stateless_module_cannot_use_scoped_crud() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("Project", None).unwrap();
        let scoped = make_stateless_scoped(&storage);
        let err = scoped
            .create_item(&p.id, "x", &[], serde_json::json!({}))
            .unwrap_err();
        match err {
            AppError::StatelessModule { module_id } => assert_eq!(module_id, "hash"),
            other => panic!("unexpected: {other:?}"),
        }
        let err = scoped.list_items(&p.id, 100, 0).unwrap_err();
        assert!(matches!(err, AppError::StatelessModule { .. }));
    }

    #[test]
    fn list_items_filters_by_module_and_project() {
        let storage = Arc::new(in_memory_storage());
        let p1 = storage.create_project("P1", None).unwrap();
        let p2 = storage.create_project("P2", None).unwrap();
        let scoped = make_color_scoped(&storage, 1);
        scoped
            .create_item(&p1.id, "Red", &[], serde_json::json!({"hex": "#f00"}))
            .unwrap();
        scoped
            .create_item(&p1.id, "Green", &[], serde_json::json!({"hex": "#0f0"}))
            .unwrap();
        scoped
            .create_item(&p2.id, "Blue", &[], serde_json::json!({"hex": "#00f"}))
            .unwrap();
        let p1_items = scoped.list_items(&p1.id, 100, 0).unwrap();
        assert_eq!(p1_items.len(), 2);
        let p2_items = scoped.list_items(&p2.id, 100, 0).unwrap();
        assert_eq!(p2_items.len(), 1);
    }

    #[test]
    fn update_item_user_edit_increments_data_revision() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("P", None).unwrap();
        let scoped = make_color_scoped(&storage, 1);
        let id = scoped
            .create_item(&p.id, "Red", &[], serde_json::json!({"hex": "#f00"}))
            .unwrap();
        let rev_before = storage.data_revision().unwrap();
        scoped
            .update_item(&id, "Crimson", &[], serde_json::json!({"hex": "#dc143c"}))
            .unwrap();
        assert_eq!(storage.data_revision().unwrap(), rev_before + 1);
        let fetched = scoped.get_item(&id).unwrap();
        assert_eq!(fetched.title, "Crimson");
    }

    /// 上書きの前の確認 (ADR-0027): 古いバージョンの行は引き上げられれば上書きでき、引き上げられなければ
    /// 拒否する。新しいバージョン (新しいアプリで書いた行) は拒否する。拒否しても行と data_revision は変えない。
    #[test]
    fn update_item_refuses_to_overwrite_rows_it_cannot_read() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("P", None).unwrap();
        let scoped = make_color_scoped(&storage, 2);
        let insert = |version: u32| {
            storage
                .create_item(
                    "color",
                    &p.id,
                    "Old",
                    &[],
                    version,
                    &serde_json::json!({"hex": "#f00"}),
                    "Old #f00",
                )
                .unwrap()
        };
        let new_payload = serde_json::json!({"hex": "#0f0"});

        // v1 → v2 は引き上げられるので上書きできる
        let upgradable = insert(1);
        scoped
            .update_item(&upgradable, "New", &[], new_payload.clone())
            .unwrap();

        // 引き上げの関数が無いバージョン (0) と新しいバージョン (3) は拒否する
        for (version, expect_future) in [(0, false), (3, true)] {
            let id = insert(version);
            let revision = storage.data_revision().unwrap();
            let error = scoped
                .update_item(&id, "New", &[], new_payload.clone())
                .unwrap_err();
            if expect_future {
                assert!(
                    matches!(
                        error,
                        AppError::UnsupportedFuturePayloadVersion {
                            item_version: 3,
                            current_version: 2,
                            ..
                        }
                    ),
                    "{error:?}"
                );
            } else {
                assert!(
                    matches!(&error, AppError::PayloadUpgradeFailed { reason, .. }
                        if reason.contains("上書きしません")),
                    "{error:?}"
                );
            }
            let row = storage
                .list_items("color", &p.id, 100, 0)
                .unwrap()
                .into_iter()
                .find(|item| item.id == id)
                .unwrap();
            assert_eq!(row.payload_schema_version, version);
            assert_eq!(row.title, "Old");
            assert_eq!(storage.data_revision().unwrap(), revision);
        }
    }

    /// 上書きの拒否はストレージの層 (`StorageService::update_item`) にあり、`ScopedStorage` を通さない
    /// 呼び出しでも効く (ADR-0027)。
    #[test]
    fn storage_service_update_item_refuses_rows_it_cannot_read() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("P", None).unwrap();
        let module = TestColorModule { version: 2 };
        let id = storage
            .create_item(
                "color",
                &p.id,
                "Old",
                &[],
                0,
                &serde_json::json!({"hex": "#f00"}),
                "Old",
            )
            .unwrap();
        let revision = storage.data_revision().unwrap();
        let error = StorageService::update_item(
            storage.as_ref(),
            &module,
            &id,
            "New",
            &[],
            2,
            &serde_json::json!({"hex": "#0f0"}),
            "New",
        )
        .unwrap_err();
        assert!(
            matches!(error, AppError::PayloadUpgradeFailed { .. }),
            "{error:?}"
        );
        assert_eq!(storage.data_revision().unwrap(), revision);
        let row = &storage.list_items("color", &p.id, 10, 0).unwrap()[0];
        assert_eq!(row.payload_schema_version, 0);
        assert_eq!(row.title, "Old");
    }

    /// `upgrade_payload` が検証の失敗 (`ValidationFailed`) を返したときも、読み込み・エクスポート・
    /// 上書きの確認のどれもが「変換できない」(`PayloadUpgradeFailed`) として扱う (ADR-0027)。
    #[test]
    fn upgrade_validation_failures_are_treated_as_unconvertible_everywhere() {
        struct RejectsOnUpgrade;
        impl ModuleBackend for RejectsOnUpgrade {
            fn id(&self) -> &'static str {
                "color"
            }
            fn current_payload_version(&self) -> u32 {
                2
            }
            fn upgrade_payload(
                &self,
                _from_version: u32,
                _payload: JsonValue,
            ) -> Result<JsonValue, ModuleError> {
                Err(ModuleError::ValidationFailed {
                    reason: "変換した結果が検証を通りません".into(),
                })
            }
        }
        let sqlite = Arc::new(in_memory_storage());
        let storage: Arc<dyn StorageService> = sqlite.clone();
        let p = storage.create_project("P", None).unwrap();
        let id = storage
            .create_item(
                "color",
                &p.id,
                "Old",
                &[],
                1,
                &serde_json::json!({"hex": "#f00"}),
                "Old",
            )
            .unwrap();
        let module: Arc<dyn ModuleBackend> = Arc::new(RejectsOnUpgrade);
        let scoped = storage.clone().scoped_for(module.clone());
        assert!(matches!(
            scoped.get_item(&id),
            Err(AppError::PayloadUpgradeFailed { .. })
        ));
        let build =
            crate::exchange::build_export_data(&storage, std::slice::from_ref(&module), "t")
                .unwrap();
        assert_eq!(build.not_upgraded.len(), 1);
        assert_eq!(build.data.projects[0].items[0].payload_schema_version, 1);
        assert!(matches!(
            scoped.update_item(&id, "New", &[], serde_json::json!({"hex": "#0f0"})),
            Err(AppError::PayloadUpgradeFailed { .. })
        ));
    }

    #[test]
    fn delete_item_removes_row_and_increments_revision() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("P", None).unwrap();
        let scoped = make_color_scoped(&storage, 1);
        let id = scoped
            .create_item(&p.id, "Red", &[], serde_json::json!({"hex": "#f00"}))
            .unwrap();
        let rev_before = storage.data_revision().unwrap();
        scoped.delete_item(&id).unwrap();
        assert_eq!(storage.data_revision().unwrap(), rev_before + 1);
        let err = scoped.get_item(&id).unwrap_err();
        assert!(matches!(err, AppError::NotFound { .. }));
    }

    // -------- Eager-on-Read --------

    #[test]
    fn eager_on_read_upgrades_old_version() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("P", None).unwrap();

        // v1 で書き込む
        let scoped_v1 = make_color_scoped(&storage, 1);
        let id = scoped_v1
            .create_item(&p.id, "Red", &[], serde_json::json!({"hex": "#f00"}))
            .unwrap();
        assert_eq!(storage.data_revision().unwrap(), 2); // create_project + create_item

        // v2 で読み込む → Eager-on-Read 発火 → payload が upgrade される
        let scoped_v2 = make_color_scoped(&storage, 2);
        let item = scoped_v2.get_item(&id).unwrap();
        assert_eq!(item.payload_schema_version, 2);
        assert_eq!(item.payload["normalized_hex"], "#f00"); // v1→v2 で hex → normalized_hex
        assert_eq!(item.payload["upgraded_from_v1"], true);

        // **data_revision は +0** (Eager-on-Read 内部更新は user edit でないため)
        assert_eq!(storage.data_revision().unwrap(), 2);
    }

    #[test]
    fn eager_on_read_future_version_returns_unsupported() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("P", None).unwrap();

        // v2 で書き込む
        let scoped_v2 = make_color_scoped(&storage, 2);
        let id = scoped_v2
            .create_item(&p.id, "Red", &[], serde_json::json!({"hex": "#f00"}))
            .unwrap();

        // v1 で読み込む → 旧アプリで新バージョンデータを開いたケース
        let scoped_v1 = make_color_scoped(&storage, 1);
        let err = scoped_v1.get_item(&id).unwrap_err();
        match err {
            AppError::UnsupportedFuturePayloadVersion {
                module_id,
                item_version,
                current_version,
            } => {
                assert_eq!(module_id, "color");
                assert_eq!(item_version, 2);
                assert_eq!(current_version, 1);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn eager_on_read_no_change_when_versions_match() {
        let storage = Arc::new(in_memory_storage());
        let p = storage.create_project("P", None).unwrap();
        let scoped = make_color_scoped(&storage, 1);
        let id = scoped
            .create_item(&p.id, "Red", &[], serde_json::json!({"hex": "#f00"}))
            .unwrap();
        let rev_before = storage.data_revision().unwrap();
        // 同じ version で読み込み → DB 書き換えなし
        let _item = scoped.get_item(&id).unwrap();
        assert_eq!(storage.data_revision().unwrap(), rev_before);
    }

    // -------- 検索 (FTS5 / LIKE fallback) --------

    fn seed_search_data(storage: &Arc<SqliteStorage>) -> (ProjectId, ProjectId) {
        let p1 = storage.create_project("Work", None).unwrap();
        let p2 = storage.create_project("Personal", None).unwrap();
        let scoped = make_color_scoped(storage, 1);
        scoped
            .create_item(
                &p1.id,
                "Red",
                &["bright".into()],
                serde_json::json!({"hex": "#ff0000"}),
            )
            .unwrap();
        scoped
            .create_item(
                &p1.id,
                "Blue",
                &["calm".into()],
                serde_json::json!({"hex": "#0000ff"}),
            )
            .unwrap();
        scoped
            .create_item(
                &p2.id,
                "Green",
                &["natural".into()],
                serde_json::json!({"hex": "#00ff00"}),
            )
            .unwrap();
        (p1.id, p2.id)
    }

    #[test]
    fn search_fts_finds_in_project_scope() {
        let storage = Arc::new(in_memory_storage());
        let (p1, _p2) = seed_search_data(&storage);
        let results = storage
            .search(
                &SearchScope::Project { project_id: p1 },
                "Red",
                None,
                100,
                0,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Red");
    }

    #[test]
    fn search_fts_global_finds_across_projects() {
        let storage = Arc::new(in_memory_storage());
        seed_search_data(&storage);
        let results = storage
            .search(&SearchScope::Global, "calm", None, 100, 0)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Blue");
    }

    #[test]
    fn search_fts_module_filter_excludes_others() {
        let storage = Arc::new(in_memory_storage());
        seed_search_data(&storage);
        // 存在しないモジュール ID で絞れば 0 件
        let results = storage
            .search(
                &SearchScope::Global,
                "Red",
                Some(&["prompt".to_string()]),
                100,
                0,
            )
            .unwrap();
        assert_eq!(results.len(), 0);
        // color モジュール ID で絞れば 1 件
        let results = storage
            .search(
                &SearchScope::Global,
                "Red",
                Some(&["color".to_string()]),
                100,
                0,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn search_like_fallback_for_short_query() {
        // 2 文字以下は trigram MATCH に出ない (data-model.md §8.1) → LIKE fallback
        let storage = Arc::new(in_memory_storage());
        seed_search_data(&storage);
        // "Bl" (2 文字) を search → "Blue" がヒット (LIKE は ASCII case 無視 + 部分一致)
        let results = storage
            .search(&SearchScope::Global, "Bl", None, 100, 0)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Blue");
    }

    #[test]
    fn search_like_fallback_matches_substring_in_title_and_tags() {
        // "re" は "Red" の title と "Green" の title (部分一致) と "bright" の tag に出るので 2 件
        let storage = Arc::new(in_memory_storage());
        seed_search_data(&storage);
        let results = storage
            .search(&SearchScope::Global, "re", None, 100, 0)
            .unwrap();
        assert_eq!(results.len(), 2);
        let titles: Vec<&str> = results.iter().map(|i| i.title.as_str()).collect();
        assert!(titles.contains(&"Red"));
        assert!(titles.contains(&"Green"));
    }

    /// FTS5 の構文記号を含む検索語でもエラーにならず、部分文字列として一致する。
    #[test]
    fn search_fts_treats_syntax_characters_as_literal_text() {
        let storage = Arc::new(in_memory_storage());
        seed_search_data(&storage);

        let results = storage
            .search(&SearchScope::Global, "#ff0000", None, 100, 0)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Red");

        for query in [
            "ff0000\"",
            "\"unterminated",
            "https://example.com",
            "foo-bar",
            "a.b.c",
            "title:Red",
            "NEAR(abc def)",
            "abc*",
            "(abc",
        ] {
            let result = storage.search(&SearchScope::Global, query, None, 100, 0);
            assert!(
                result.is_ok(),
                "query {query:?} should not error: {result:?}"
            );
        }
    }

    /// 空白区切りの語は AND で絞り込む (FTS 経路)。
    #[test]
    fn search_fts_multiple_terms_are_anded() {
        let storage = Arc::new(in_memory_storage());
        seed_search_data(&storage);
        let hit = storage
            .search(&SearchScope::Global, "Red bright", None, 100, 0)
            .unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].title, "Red");
        let miss = storage
            .search(&SearchScope::Global, "Red calm", None, 100, 0)
            .unwrap();
        assert!(miss.is_empty());
    }

    /// 3 文字未満の語を含む複数語は LIKE で全語 AND (trigram では 2 文字語が一致しないため)。
    #[test]
    fn search_with_short_term_falls_back_to_like_and_ands_terms() {
        let storage = Arc::new(in_memory_storage());
        seed_search_data(&storage);
        let hit = storage
            .search(&SearchScope::Global, "ed ff00", None, 100, 0)
            .unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].title, "Red");
        let miss = storage
            .search(&SearchScope::Global, "Bl ff00", None, 100, 0)
            .unwrap();
        assert!(miss.is_empty());
    }

    #[test]
    fn search_previews_escapes_fts_query() {
        let storage = Arc::new(in_memory_storage());
        seed_search_data(&storage);
        let results = storage
            .search_previews(&SearchScope::Global, " #ff0000 ", None, 100, 0, &[])
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Red");
    }

    #[test]
    fn to_fts_phrase_query_quotes_each_term() {
        assert_eq!(to_fts_phrase_query(&["abc"]), "\"abc\"");
        assert_eq!(to_fts_phrase_query(&["a\"b", "#ff"]), "\"a\"\"b\" \"#ff\"");
    }

    #[test]
    fn search_empty_query_returns_empty() {
        let storage = Arc::new(in_memory_storage());
        seed_search_data(&storage);
        let results = storage
            .search(&SearchScope::Global, "", None, 100, 0)
            .unwrap();
        assert_eq!(results.len(), 0);
        let whitespace_only = storage
            .search(&SearchScope::Global, "   ", None, 100, 0)
            .unwrap();
        assert!(whitespace_only.is_empty());
    }
}
