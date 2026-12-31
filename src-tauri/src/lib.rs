//! MyMyTools のエントリポイント (`architecture.md` §2)。
//!
//! - Tauri `setup` フック内で `app_data_dir()` を解決し `data.sqlite` を開く
//!   (`architecture.md` §8 / `data-model.md` §2: ユーザーデータ物理分離)
//! - `modules::registry::module_backends()` + `SqliteStorage` から `AppState::build`
//! - `app.manage(state)` で共有状態として登録 (`module-contract.md` §5.1)
//! - `modules::registry::register_invoke_handler` が `generate_handler!` で各モジュールの
//!   `#[tauri::command]` を集中登録する (ADR-0004 §5.1)
//!
//! 後続フェーズで:
//! - items CRUD (ScopedStorage) + Eager-on-Read (ADR-0006)
//! - Backup 3 系統 (ADR-0007)
//! - 各モジュール本実装 (M-Hash file hash / M-Color / M-Link / M-Memo / M-Prompt)

pub mod backup;
pub mod commands;
pub mod error;
pub mod exchange;
pub mod module;
pub mod modules;
pub mod operations;
pub mod settings;
pub mod state;
pub mod storage;
pub mod time;

use std::sync::Arc;

use tauri::Manager;

use crate::backup::{BackupKind, BackupService, LocalBackupService};
use crate::error::AppError;
use crate::settings::SettingsState;
use crate::state::AppState;
use crate::storage::{SqliteStorage, StorageService};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
// `tauri::generate_context!()` マクロがコンパイル時にスレッド生成プリミティブへ展開するため、
// clippy.toml の disallowed-methods (ADR-0009 R-2) が誤検知する。フレームワーク内部の
// スレッド生成でありユーザーコードの規約違反ではないため局所的に許可する。
// 直接スレッドを生成するユーザーコードは ADR-0010 §2.5 の grep fallback で検出される。
#[allow(clippy::disallowed_methods)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_shell::init());
    // Tauri installs a default menu only on macOS. Keep Windows without a menu bar.
    #[cfg(target_os = "macos")]
    let builder = builder
        .menu(|app| {
            let menu = tauri::menu::Menu::default(app)?;
            // The default macOS Quit action terminates without requesting a
            // window close. Route Cmd+Q through the same unsaved-document guard.
            if let Some(tauri::menu::MenuItemKind::Submenu(application)) = menu.items()?.first() {
                let count = application.items()?.len();
                if count > 0 {
                    application.remove_at(count - 1)?;
                    application.append(&tauri::menu::MenuItem::with_id(
                        app,
                        "mym-close",
                        "終了",
                        true,
                        Some("CmdOrCtrl+Q"),
                    )?)?;
                }
            }
            Ok(menu)
        })
        .on_menu_event(|app, event| {
            if event.id().as_ref() == "mym-close" {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.close();
                }
            }
        });
    let builder = builder.setup(|app| {
        // ユーザーデータディレクトリ解決 (`architecture.md` §8 / `data-model.md` §2)
        let data_dir = app
            .path()
            .app_data_dir()
            .map_err(|e| format!("failed to resolve app_data_dir: {e}"))?;
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| format!("failed to create data dir {}: {e}", data_dir.display()))?;
        let db_path = data_dir.join("data.sqlite");
        let backups_root = data_dir.join("backups");
        let settings_path = data_dir.join("settings.json");

        // ストレージを開き、起動時のデータ処理とそのためのバックアップを済ませる (`prepare_storage`)。
        // Eager-on-Read が動きうる AppState (画面の command) はこの後に作る
        let backends = modules::registry::module_backends();
        let (storage, backup) = prepare_storage(&db_path, &backups_root, &backends)?;

        // 起動時 auto バックアップ判定 (`data-model.md` §13.3): 24h 経過 + revision 変化
        // 取得は短時間 (~数百 ms) のため起動 setup 内で同期実行。失敗してもアプリは
        // 起動し、エラーは tracing で残す (UI には次回起動時に再判定で再試行される)
        try_take_auto_backup(backup.as_ref());

        // モジュールレジストリ + storage + backup → AppState (`module-contract.md` §2)
        let app_state = AppState::build(backends, storage, backup)
            .map_err(|e| format!("AppState::build failed: {e}"))?;
        app.manage(app_state);
        app.manage(SettingsState::new(settings_path));
        Ok(())
    });
    let builder = modules::registry::register_invoke_handler(builder);
    builder
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// 起動時に開いたストレージとバックアップサービス (`prepare_storage` の結果)。
type PreparedStorage = (Arc<dyn StorageService>, Arc<dyn BackupService>);

/// 起動時のストレージの準備。この順に行い、どれかが失敗したら起動を止める (エラーの文を返す)。
///
/// 1. DB schema migration を `SqliteStorage::open` の外で行う (ADR-0011 §2.4。pre-migration バックアップ)
/// 2. SQLite を開いて schema を確認する (`data-model.md` §4 / §13)
/// 3. バックアップサービス (ADR-0007)
/// 4. Link / Memo 分離前の単独 Memo の再所属 (ADR-0016。`pre-split-linkmemo`)
/// 5. payload のバージョンを上げたモジュールの、最初の変換の前のバックアップ (ADR-0027。`pre-payload-<id>-v<N>`)
///
/// 5. は Eager-on-Read が動きうる処理 (`AppState` の command) より前に終える。
fn prepare_storage(
    db_path: &std::path::Path,
    backups_root: &std::path::Path,
    backends: &[Arc<dyn module::ModuleBackend>],
) -> Result<PreparedStorage, String> {
    storage::bootstrap::migrate_if_needed(db_path, backups_root)
        .map_err(|e| format!("DB schema migration failed for {}: {e}", db_path.display()))?;
    let sqlite_storage = Arc::new(
        SqliteStorage::open(db_path)
            .map_err(|e| format!("failed to open SQLite at {}: {e}", db_path.display()))?,
    );
    let storage: Arc<dyn StorageService> = sqlite_storage.clone();
    let backup: Arc<dyn BackupService> = Arc::new(LocalBackupService::new(
        backups_root.to_path_buf(),
        Arc::clone(&storage),
    ));
    migrate_linkmemo_split_with_backup(sqlite_storage.as_ref(), || {
        backup
            .take(BackupKind::PreOp {
                prefix: "pre-split-linkmemo".into(),
            })
            .map(|_| ())
    })
    .map_err(|e| format!("Link / Memo data migration failed: {e}"))?;
    take_payload_upgrade_backups_with(storage.as_ref(), backup.as_ref(), backends)
        .map_err(|e| format!("backup before payload upgrade failed: {e}"))?;
    Ok((storage, backup))
}

/// `take_payload_upgrade_backups` を、`backup` の pre-op バックアップで行う。起動時と、アプリの中の
/// リストアの後 (`core_backup_restore`) に呼ぶ (ADR-0027)。
pub(crate) fn take_payload_upgrade_backups_with(
    storage: &dyn StorageService,
    backup: &dyn BackupService,
    backends: &[Arc<dyn module::ModuleBackend>],
) -> Result<Vec<String>, AppError> {
    take_payload_upgrade_backups(storage, backends, |prefix| {
        backup
            .take(BackupKind::PreOp {
                prefix: prefix.to_string(),
            })
            .map(|_| ())
    })
}

fn migrate_linkmemo_split_with_backup(
    storage: &SqliteStorage,
    take_backup: impl FnOnce() -> Result<(), AppError>,
) -> Result<usize, AppError> {
    let count = storage.legacy_linkmemo_memo_count()?;
    if count == 0 {
        return Ok(0);
    }
    take_backup()?;
    let moved = storage.migrate_legacy_linkmemo_memos()?;
    if moved != count {
        return Err(AppError::Storage(format!(
            "legacy memo count changed during startup migration: expected {count}, moved {moved}"
        )));
    }
    tracing::info!(moved, "legacy LinkMemo rows migrated to Memo module");
    Ok(moved)
}

/// payload の引き上げ前のバックアップ (`pre-payload-<module_id>-v<バージョン>`) のファイル名の prefix。
fn payload_upgrade_backup_prefix(module_id: &str, version: u32) -> String {
    format!("pre-payload-{module_id}-v{version}")
}

/// payload のバージョンを上げたモジュールに古いバージョンの行があり、そのバージョンへの引き上げのためのバックアップを
/// まだ取っていなければ、pre-op backup を 1 回取って `meta` に記録する (ADR-0027)。
///
/// - 記録 (`meta.payload_upgrade_backup.<module_id>`) が今のバージョン以上なら、行を調べずに飛ばす
/// - 古いバージョンの行が無ければ取らない (記録もしない)。取込は変換してから書く。古いバージョンの行が後から入る
///   経路は、記録の無いバックアップのリストア (`core_backup_restore` がその場で取り直す) と、記録が
///   付いた後に旧バージョンのアプリで作った行 (防がない。ADR-0027 の Consequences)
/// - 変換できない行は古いバージョンのまま残るので、記録が無いと起動のたびに取ることになる。そのための記録
/// - stateless モジュールは行を持たないので見ない
///
/// 戻り値は取ったバックアップの prefix。失敗は呼び出し側が起動の失敗にする。
fn take_payload_upgrade_backups(
    storage: &dyn StorageService,
    modules: &[Arc<dyn module::ModuleBackend>],
    mut take_backup: impl FnMut(&str) -> Result<(), AppError>,
) -> Result<Vec<String>, AppError> {
    let mut taken = Vec::new();
    for module in modules.iter().filter(|m| !m.is_stateless()) {
        let module_id = module.id();
        let current = module.current_payload_version();
        if storage.payload_upgrade_backup_version(module_id)? >= current {
            continue;
        }
        if !storage.has_items_older_than(module_id, current)? {
            continue;
        }
        let prefix = payload_upgrade_backup_prefix(module_id, current);
        take_backup(&prefix)?;
        storage.set_payload_upgrade_backup_version(module_id, current)?;
        tracing::info!(
            module_id,
            version = current,
            "backup taken before payload upgrade"
        );
        taken.push(prefix);
    }
    Ok(taken)
}

/// 起動時の auto バックアップ判定 + 取得 (`data-model.md` §13.3 / ADR-0007 §2.3)。
///
/// ベストエフォート: いずれの段階で失敗してもアプリ起動は継続する (エラーは tracing
/// に記録するのみ)。次回起動時の判定で `data_revision != last_backup_revision` がまだ
/// 成り立つため自動的にリトライされる (ADR-0007 §4.2 「失敗時はトーストで通知 + ログ。
/// 再試行は次回起動時に自然に行われる」)。
fn try_take_auto_backup(backup: &dyn BackupService) {
    match backup.should_take_auto() {
        Ok(false) => {}
        Ok(true) => match backup.take(BackupKind::Auto) {
            Ok(record) => {
                tracing::info!(
                    path = %record.path.display(),
                    revision = record.data_revision,
                    "auto backup taken at startup"
                );
            }
            Err(e) => {
                tracing::error!(error = %e, "startup auto backup failed; will retry next launch");
            }
        },
        Err(e) => {
            tracing::error!(error = %e, "should_take_auto check failed");
        }
    }
}

#[cfg(test)]
mod startup_data_migration_tests {
    use super::*;
    use crate::modules::vector::testing::{
        module_backends_at, pre_payload_prefix, valid_payload, vector_backend_at, versions, CURRENT,
    };
    use serde_json::json;

    #[test]
    fn backup_failure_prevents_linkmemo_split() {
        let storage = SqliteStorage::open(":memory:").unwrap();
        let project = storage.create_project("Project", None).unwrap();
        storage
            .create_item(
                "linkmemo",
                &project.id,
                "Legacy",
                &[],
                1,
                &json!({"type":"memo","target":null,"body":"body"}),
                "Legacy body",
            )
            .unwrap();

        let result = migrate_linkmemo_split_with_backup(&storage, || {
            Err(AppError::Io("backup failed".into()))
        });
        assert!(matches!(result, Err(AppError::Io(_))));
        assert_eq!(storage.legacy_linkmemo_memo_count().unwrap(), 1);
        assert!(storage
            .list_items("memo", &project.id, 100, 0)
            .unwrap()
            .is_empty());
    }

    /// バージョンだけを持つテスト用のモジュール
    struct Versioned(&'static str, u32);
    impl module::ModuleBackend for Versioned {
        fn id(&self) -> &'static str {
            self.0
        }
        fn current_payload_version(&self) -> u32 {
            self.1
        }
    }

    struct Stateless;
    impl module::ModuleBackend for Stateless {
        fn id(&self) -> &'static str {
            "hash"
        }
        fn is_stateless(&self) -> bool {
            true
        }
    }

    fn insert(storage: &SqliteStorage, module_id: &str, version: u32) {
        let project = storage.create_project("Project", None).unwrap();
        storage
            .create_item(
                module_id,
                &project.id,
                "Item",
                &[],
                version,
                &json!({}),
                "Item",
            )
            .unwrap();
    }

    #[test]
    fn backup_is_taken_once_before_the_first_payload_upgrade() {
        let storage = SqliteStorage::open(":memory:").unwrap();
        insert(&storage, "vector", 1);
        insert(&storage, "memo", 1);
        let modules: Vec<Arc<dyn module::ModuleBackend>> = vec![
            Arc::new(Versioned("vector", 2)),
            Arc::new(Versioned("memo", 1)),
            Arc::new(Stateless),
        ];
        let revision = storage.data_revision().unwrap();
        let mut prefixes = Vec::new();
        let taken = take_payload_upgrade_backups(&storage, &modules, |prefix| {
            prefixes.push(prefix.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(taken, vec!["pre-payload-vector-v2".to_string()]);
        assert_eq!(prefixes, taken);
        assert_eq!(storage.payload_upgrade_backup_version("vector").unwrap(), 2);
        assert_eq!(storage.payload_upgrade_backup_version("memo").unwrap(), 0);
        // 記録は内容の変更ではない
        assert_eq!(storage.data_revision().unwrap(), revision);

        // 変換できない行が v1 のまま残っていても、2 回目からは取らない
        let taken = take_payload_upgrade_backups(&storage, &modules, |_| {
            panic!("backup must not be taken twice")
        })
        .unwrap();
        assert!(taken.is_empty());

        // 次にバージョンを上げたときは、そのバージョンのためにもう一度取る
        let modules: Vec<Arc<dyn module::ModuleBackend>> = vec![Arc::new(Versioned("vector", 3))];
        let taken = take_payload_upgrade_backups(&storage, &modules, |_| Ok(())).unwrap();
        assert_eq!(taken, vec!["pre-payload-vector-v3".to_string()]);
        assert_eq!(storage.payload_upgrade_backup_version("vector").unwrap(), 3);
    }

    #[test]
    fn no_backup_without_rows_to_upgrade() {
        let storage = SqliteStorage::open(":memory:").unwrap();
        insert(&storage, "vector", 2);
        insert(&storage, "color", 1);
        let modules: Vec<Arc<dyn module::ModuleBackend>> = vec![
            Arc::new(Versioned("vector", 2)),
            Arc::new(Versioned("prompt", 2)),
        ];
        let taken =
            take_payload_upgrade_backups(&storage, &modules, |_| panic!("nothing to upgrade"))
                .unwrap();
        assert!(taken.is_empty());
        assert_eq!(storage.payload_upgrade_backup_version("vector").unwrap(), 0);
        assert_eq!(storage.payload_upgrade_backup_version("prompt").unwrap(), 0);
    }

    #[test]
    fn failed_backup_is_not_recorded_and_stops_startup() {
        let storage = SqliteStorage::open(":memory:").unwrap();
        insert(&storage, "vector", 1);
        let modules: Vec<Arc<dyn module::ModuleBackend>> = vec![Arc::new(Versioned("vector", 2))];
        let result = take_payload_upgrade_backups(&storage, &modules, |_| {
            Err(AppError::Io("disk full".into()))
        });
        assert!(matches!(result, Err(AppError::Io(_))));
        assert_eq!(storage.payload_upgrade_backup_version("vector").unwrap(), 0);
        // 次の起動でもう一度試す
        let taken = take_payload_upgrade_backups(&storage, &modules, |_| Ok(())).unwrap();
        assert_eq!(taken.len(), 1);
    }

    #[test]
    fn payload_upgrade_backup_reaches_the_backup_directory() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::open(dir.path().join("data.sqlite")).unwrap());
        insert(storage.as_ref(), "vector", 1);
        let backup = LocalBackupService::new(
            dir.path().join("backups"),
            Arc::clone(&storage) as Arc<dyn StorageService>,
        );
        let modules: Vec<Arc<dyn module::ModuleBackend>> =
            vec![Arc::new(modules::vector::VectorModule)];
        assert_eq!(modules[0].current_payload_version(), CURRENT);
        take_payload_upgrade_backups(storage.as_ref(), &modules, |prefix| {
            backup
                .take(BackupKind::PreOp {
                    prefix: prefix.to_string(),
                })
                .map(|_| ())
        })
        .unwrap();
        let records = backup.list().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].kind,
            BackupKind::PreOp {
                prefix: pre_payload_prefix(CURRENT)
            }
        );
        // バックアップの中の行は v1 のまま (変換の前のバックアップ)
        let copy = SqliteStorage::open(&records[0].path).unwrap();
        assert!(copy.has_items_older_than("vector", CURRENT).unwrap());
    }

    /// pre-op のフォルダにある、バージョン `version` の引き上げの前のバックアップ。
    fn pre_payload_backups_for(backups_root: &std::path::Path, version: u32) -> Vec<String> {
        let prefix = format!("{}-", pre_payload_prefix(version));
        let mut names: Vec<String> = std::fs::read_dir(backups_root.join("pre-op"))
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    .filter(|name| name.starts_with(&prefix))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn pre_payload_backups(backups_root: &std::path::Path) -> Vec<String> {
        pre_payload_backups_for(backups_root, CURRENT)
    }

    /// バージョンを 3 にしたとき、起動の手順が v1 と v2 の行の最初の変換の前に `pre-payload-vector-v3` を
    /// 1 回だけ取り、行は変えない (ADR-0027 の規則 1、§3.9)。バージョンが 2 のときに v2 のバックアップを取った後でも取る。
    #[test]
    fn startup_takes_the_v3_backup_once_for_v1_and_v2_rows() {
        for rows in [&[1u32, 2][..], &[1], &[2]] {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("data.sqlite");
            let backups_root = dir.path().join("backups");
            let v1 = json!({ "svg": "<svg xmlns=\"http://www.w3.org/2000/svg\"/>", "text": "" });
            let v2 = valid_payload(2, "full");
            {
                let storage = SqliteStorage::open(&db_path).unwrap();
                let project = storage.create_project("P", None).unwrap();
                for version in rows {
                    let payload = if *version == 1 { &v1 } else { &v2 };
                    storage
                        .create_item(
                            "vector",
                            &project.id,
                            "作品",
                            &[],
                            *version,
                            payload,
                            "作品",
                        )
                        .unwrap();
                }
            }
            // バージョンが 2 のアプリで一度起動していた (v1 の行があれば v2 のバックアップを取る)
            let (storage, _backup) =
                prepare_storage(&db_path, &backups_root, &module_backends_at(2)).unwrap();
            let v2_backups = pre_payload_backups_for(&backups_root, 2).len();
            assert_eq!(v2_backups, usize::from(rows.contains(&1)), "{rows:?}");
            drop(storage);

            let (storage, _backup) =
                prepare_storage(&db_path, &backups_root, &module_backends_at(3)).unwrap();
            assert_eq!(
                pre_payload_backups_for(&backups_root, 3).len(),
                1,
                "{rows:?}"
            );
            assert_eq!(storage.payload_upgrade_backup_version("vector").unwrap(), 3);
            // 行は変えない (変換は読んだときに Eager-on-Read が行う)
            let project = &storage.list_projects().unwrap()[0];
            let mut stored: Vec<u32> = storage
                .list_items("vector", &project.id, 10, 0)
                .unwrap()
                .iter()
                .map(|row| row.payload_schema_version)
                .collect();
            stored.sort();
            assert_eq!(stored, rows, "{rows:?}");
            drop(storage);
            // 2 回目の起動では取らない
            prepare_storage(&db_path, &backups_root, &module_backends_at(3)).unwrap();
            assert_eq!(pre_payload_backups_for(&backups_root, 3).len(), 1);
            assert_eq!(pre_payload_backups_for(&backups_root, 2).len(), v2_backups);
        }
    }

    /// 起動時のバックアップの接頭辞は、モジュールのバージョンの定数から決まる (今のバージョンは本物の `VectorModule`、v3 は
    /// バージョンが 2 の間は `VectorModuleAt(3)`)。
    #[test]
    fn payload_backup_prefix_follows_the_version_constant() {
        for version in versions() {
            let storage = SqliteStorage::open(":memory:").unwrap();
            insert(&storage, "vector", version - 1);
            let modules: Vec<Arc<dyn module::ModuleBackend>> = vec![vector_backend_at(version)];
            let taken = take_payload_upgrade_backups(&storage, &modules, |_| Ok(())).unwrap();
            assert_eq!(taken, vec![pre_payload_prefix(version)]);
        }
    }

    /// 起動の手順 (`prepare_storage`、`run()` の setup が AppState::build の前に呼ぶ) が、
    /// v1 の作品の最初の変換の前にバックアップを取り、行は変えない (ADR-0027)。
    #[test]
    fn startup_takes_the_payload_upgrade_backup_before_any_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("data.sqlite");
        let backups_root = dir.path().join("backups");
        let v1 = json!({ "svg": "<svg xmlns=\"http://www.w3.org/2000/svg\"/>", "text": "" });
        {
            let storage = SqliteStorage::open(&db_path).unwrap();
            let project = storage.create_project("P", None).unwrap();
            storage
                .create_item("vector", &project.id, "古い作品", &[], 1, &v1, "古い作品")
                .unwrap();
        }
        let backends = modules::registry::module_backends();
        let (storage, _backup) = prepare_storage(&db_path, &backups_root, &backends).unwrap();
        assert_eq!(pre_payload_backups(&backups_root).len(), 1);
        let project = &storage.list_projects().unwrap()[0];
        let row = &storage.list_items("vector", &project.id, 10, 0).unwrap()[0];
        assert_eq!(row.payload_schema_version, 1);
        assert_eq!(row.payload, v1);
        drop(storage);
        // 2 回目の起動では取らない
        prepare_storage(&db_path, &backups_root, &backends).unwrap();
        assert_eq!(pre_payload_backups(&backups_root).len(), 1);
    }

    #[test]
    fn no_legacy_rows_skip_backup() {
        let storage = SqliteStorage::open(":memory:").unwrap();
        let called = std::cell::Cell::new(false);
        assert_eq!(
            migrate_linkmemo_split_with_backup(&storage, || {
                called.set(true);
                Ok(())
            })
            .unwrap(),
            0
        );
        assert!(!called.get());
    }
}
