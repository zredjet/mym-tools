//! インポートのコアロジック (`data-model.md` §12.3 / §12.4)。
//!
//! 部分成功方式: プロジェクトと item をそれぞれ独立トランザクションで投入し、衝突
//! (ID 重複) は **skip + 計上**、validate / upgrade_payload 失敗は **failed + 計上**
//! として `ImportSummary` に積む。他の行は継続。
//!
//! ## 1 item あたりの処理フロー (`data-model.md` §12.4)
//!
//! ```text
//! 1. JSON ルートの schema_version を見てコンバータを通す  ← 本 PR では 1 のみ受理 (将来拡張点)
//! 2. item の module_id をモジュールレジストリで解決
//! 3. ID 衝突チェック (StorageService::import_item 内部)
//! 4. payload を現行 payload_schema_version までアップグレード
//! 5. アップグレード後 payload を validate_payload() で検証
//! 6. アップグレード後 payload に対して index_text() を実行し search_text を生成
//! 7. items に INSERT (1 トランザクション、FTS5 トリガが連動)
//! ```

use std::collections::HashMap;
use std::sync::Arc;

use crate::error::AppError;
use crate::exchange::{
    ExportData, ExportScope, ImportFailure, ImportSummary, ItemExport, ProjectWithItems,
    CURRENT_EXPORT_SCHEMA_VERSION,
};
use crate::module::ModuleBackend;
use crate::storage::scoped::build_search_text;
use crate::storage::{ImportOutcome, Project, StorageService};
use crate::time::{format_jst_iso8601, parse_jst_iso8601};

/// JSON テキストを `ExportData` にパースしつつ、トップレベルの schema_version 等
/// プリチェックを行う (`data-model.md` §12.4 step 1)。
pub fn parse_export_json(json: &str) -> Result<ExportData, AppError> {
    let data: ExportData = serde_json::from_str(json).map_err(|e| AppError::Validation {
        module_id: "core.import".into(),
        reason: format!("JSON parse error: {e}"),
    })?;
    if data.schema_version != CURRENT_EXPORT_SCHEMA_VERSION {
        return Err(AppError::Validation {
            module_id: "core.import".into(),
            reason: format!(
                "unsupported export schema_version: {} (this build accepts {})",
                data.schema_version, CURRENT_EXPORT_SCHEMA_VERSION
            ),
        });
    }
    if matches!(data.scope, ExportScope::Project) && data.projects.len() != 1 {
        return Err(AppError::Validation {
            module_id: "core.import".into(),
            reason: format!(
                "scope `project` requires exactly one project, got {}",
                data.projects.len()
            ),
        });
    }
    Ok(data)
}

/// `ExportData` をストレージに取り込む。Phase 1 の部分成功方式 (`data-model.md` §12.3 /
/// §12.4) を実装する。
///
/// - pre-op バックアップは **本関数では取らない** (呼び出し側 = Tauri command の責務)
/// - 各プロジェクトと各 item は独立トランザクションで処理し、失敗は `ImportSummary` に
///   集計する
/// - プロジェクトIDが衝突した場合は配下 items を含むプロジェクト全体を skip する
///   (`data-model.md` §3.3)
/// - プロジェクト投入が Err の場合も、親が無いため配下 items は全て skip 計上する
pub fn apply_import(
    storage: &Arc<dyn StorageService>,
    modules_by_id: &HashMap<String, Arc<dyn ModuleBackend>>,
    data: &ExportData,
) -> ImportSummary {
    let mut summary = ImportSummary::new();

    // step 1-8: project + item を順に投入する。step 9 (position 補正) のために
    // 「投入を試みたスコープ」を記録しておく
    let mut touched_scopes: std::collections::BTreeSet<(String, String)> =
        std::collections::BTreeSet::new();

    for pw in &data.projects {
        match import_one_project(storage, &mut summary, pw) {
            Ok(ImportOutcome::Inserted) => {
                // 親を新規作成できた場合だけ配下 items を試す。
                for item in &pw.items {
                    let inserted_module_id = import_one_item(
                        storage,
                        modules_by_id,
                        &mut summary,
                        &pw.project.id.0,
                        item,
                    );
                    // codex PR-Y P1: **新規 INSERT が実際に発生したスコープのみ** を追跡する。
                    // skip / failed のみのスコープを normalize すると、無駄に position を書き換え
                    // data_revision +1 が発生する (= 再 import を no-op として扱う冪等性が崩れる)。
                    if let Some(module_id) = inserted_module_id {
                        touched_scopes.insert((pw.project.id.0.clone(), module_id));
                    }
                }
            }
            Ok(ImportOutcome::Skipped) => {
                // ID衝突時はプロジェクト全体を skip する (`data-model.md` §3.3)。
                for item in &pw.items {
                    summary.items_skipped += 1;
                    record_skipped_orphan(&mut summary, item);
                }
            }
            Err(_) => {
                // 親 INSERT 自体が失敗した場合も、配下 items は投入せず skip 扱い。
                for item in &pw.items {
                    summary.items_skipped += 1;
                    summary.failures.push(ImportFailure {
                        entity: "item".into(),
                        id: item.id.0.clone(),
                        module_id: Some(item.module_id.clone()),
                        reason: "parent project failed to import".into(),
                    });
                }
            }
        }
    }

    // step 9 (`data-model.md` §12.4): 投入された (project_id, module_id) スコープに対し
    // ROW_NUMBER で position を 0..N-1 に詰め直す。元 position 順 → created_at 順 → id 順で
    // タイブレーカー。エラーは ImportFailure に積むだけで止めない (部分成功方式)
    for (pid, mid) in &touched_scopes {
        let project_id = crate::storage::ProjectId::new(pid.clone());
        if let Err(e) = storage.normalize_item_positions(&project_id, mid) {
            summary.failures.push(ImportFailure {
                entity: "item".into(),
                id: format!("{pid}/{mid}"),
                module_id: Some(mid.clone()),
                reason: format!("normalize_item_positions failed: {e}"),
            });
        }
    }

    summary
}

/// プロジェクトを 1 件投入し、新規作成／ID衝突を呼び出し側へ返す。
fn import_one_project(
    storage: &Arc<dyn StorageService>,
    summary: &mut ImportSummary,
    pw: &ProjectWithItems,
) -> Result<ImportOutcome, AppError> {
    let mut project: Project = pw.project.clone().into();
    let timestamps = normalize_import_timestamp(&project.created_at).and_then(|created_at| {
        normalize_import_timestamp(&project.updated_at).map(|updated_at| (created_at, updated_at))
    });
    match timestamps {
        Ok((created_at, updated_at)) => {
            project.created_at = created_at;
            project.updated_at = updated_at;
        }
        // 既存 ID との衝突は検証より優先して skip にする (再 import の冪等性、codex PR-Z P2)
        Err(_) if storage.get_project(&project.id).is_ok() => {
            summary.projects_skipped += 1;
            return Ok(ImportOutcome::Skipped);
        }
        Err(reason) => {
            summary.projects_failed += 1;
            summary.failures.push(ImportFailure {
                entity: "project".into(),
                id: pw.project.id.0.clone(),
                module_id: None,
                reason: reason.clone(),
            });
            return Err(AppError::Validation {
                module_id: "core.import".into(),
                reason,
            });
        }
    }
    match storage.import_project(&project) {
        Ok(ImportOutcome::Inserted) => {
            summary.projects_inserted += 1;
            Ok(ImportOutcome::Inserted)
        }
        Ok(ImportOutcome::Skipped) => {
            summary.projects_skipped += 1;
            Ok(ImportOutcome::Skipped)
        }
        Err(e) => {
            summary.projects_failed += 1;
            summary.failures.push(ImportFailure {
                entity: "project".into(),
                id: pw.project.id.0.clone(),
                module_id: None,
                reason: format!("{e}"),
            });
            Err(e)
        }
    }
}

/// アイテムを 1 件投入する。失敗カテゴリ:
/// - module 未登録 → failed (`unknown module_id`)
/// - payload upgrade 失敗 → failed
/// - validate 失敗 → failed
/// - import_item の真のエラー → failed
/// - import_item の Skipped → skipped 計上
///
/// 戻り値: **新規 INSERT が成功した場合のみ** 実効 module_id。skip / failed は `None`。
fn import_one_item(
    storage: &Arc<dyn StorageService>,
    modules_by_id: &HashMap<String, Arc<dyn ModuleBackend>>,
    summary: &mut ImportSummary,
    parent_project_id: &str,
    item: &ItemExport,
) -> Option<String> {
    let (module_id, mut payload, mut from) = match normalize_legacy_linkmemo_memo(item) {
        Ok(normalized) => normalized,
        Err(reason) => {
            summary.items_failed += 1;
            summary.failures.push(ImportFailure {
                entity: "item".into(),
                id: item.id.0.clone(),
                module_id: Some(item.module_id.clone()),
                reason,
            });
            return None;
        }
    };
    let module = match modules_by_id.get(&module_id) {
        Some(m) => m,
        None => {
            summary.items_failed += 1;
            summary.failures.push(ImportFailure {
                entity: "item".into(),
                id: item.id.0.clone(),
                module_id: Some(module_id.clone()),
                reason: format!("unknown module_id: {module_id}"),
            });
            return None;
        }
    };

    // stateless モジュールに対する item があったら無視 (`module-contract.md` §9.2)。
    // 通常はエクスポート側で除外されるので、ファイル改ざん or 古い互換性問題のみが該当。
    if module.is_stateless() {
        summary.items_failed += 1;
        summary.failures.push(ImportFailure {
            entity: "item".into(),
            id: item.id.0.clone(),
            module_id: Some(module_id.clone()),
            reason: format!("module {} is stateless and cannot accept items", module_id),
        });
        return None;
    }

    // payload を現行バージョンまでアップグレード (`data-model.md` §12.4 step 4)
    let current = module.current_payload_version();
    while from < current {
        match module.upgrade_payload(from, payload) {
            Ok(next) => {
                payload = next;
                from += 1;
            }
            Err(e) => {
                summary.items_failed += 1;
                summary.failures.push(ImportFailure {
                    entity: "item".into(),
                    id: item.id.0.clone(),
                    module_id: Some(module_id.clone()),
                    reason: format!("payload upgrade {} -> {} failed: {}", from, from + 1, e),
                });
                return None;
            }
        }
    }
    if from > current {
        // エクスポート側がこのビルドより新しい payload を書いていた場合
        summary.items_failed += 1;
        summary.failures.push(ImportFailure {
            entity: "item".into(),
            id: item.id.0.clone(),
            module_id: Some(module_id.clone()),
            reason: format!(
                "payload_schema_version {} is newer than this build supports ({})",
                from, current
            ),
        });
        return None;
    }

    // validate (`data-model.md` §12.4 step 5)
    if let Err(e) = module.validate_payload(&payload) {
        summary.items_failed += 1;
        summary.failures.push(ImportFailure {
            entity: "item".into(),
            id: item.id.0.clone(),
            module_id: Some(module_id.clone()),
            reason: format!("validate failed: {e}"),
        });
        return None;
    }

    // タイムスタンプを JST_ISO8601 (29 文字固定、ADR-0005) に揃える。辞書順ソートの前提
    let (created_at, updated_at) =
        match normalize_import_timestamp(&item.created_at).and_then(|created_at| {
            normalize_import_timestamp(&item.updated_at).map(|updated_at| (created_at, updated_at))
        }) {
            Ok(timestamps) => timestamps,
            Err(reason) => {
                summary.items_failed += 1;
                summary.failures.push(ImportFailure {
                    entity: "item".into(),
                    id: item.id.0.clone(),
                    module_id: Some(module_id.clone()),
                    reason,
                });
                return None;
            }
        };

    // search_text 生成 (`data-model.md` §12.4 step 6)。通常の作成・更新と同じ組み立てを使う
    let module_text = module.index_text(&payload);
    let search_text = build_search_text(&item.title, &item.tags, &module_text);

    // INSERT
    // position は JSON の値をそのまま入れる (data-model.md §6.5)。投入後の補正は
    // `apply_import` 末尾の `normalize_item_positions` でスコープごとに ROW_NUMBER で詰め直す。
    let outcome = storage.import_item(
        &item.id,
        &crate::storage::ProjectId::new(parent_project_id.to_string()),
        &module_id,
        &item.title,
        &item.tags,
        current,
        &payload,
        &search_text,
        item.position,
        &created_at,
        &updated_at,
    );
    match outcome {
        Ok(ImportOutcome::Inserted) => {
            summary.items_inserted += 1;
            Some(module_id)
        }
        Ok(ImportOutcome::Skipped) => {
            summary.items_skipped += 1;
            None
        }
        Err(e) => {
            summary.items_failed += 1;
            summary.failures.push(ImportFailure {
                entity: "item".into(),
                id: item.id.0.clone(),
                module_id: Some(module_id),
                reason: format!("insert failed: {e}"),
            });
            None
        }
    }
}

/// export schema v1 の旧単独Memoを、module lookupより前に新しい契約へ正規化する。
fn normalize_legacy_linkmemo_memo(
    item: &ItemExport,
) -> Result<(String, serde_json::Value, u32), String> {
    let is_legacy_memo = item.module_id == "linkmemo"
        && item.payload.get("type").and_then(serde_json::Value::as_str) == Some("memo");
    if !is_legacy_memo {
        return Ok((
            item.module_id.clone(),
            item.payload.clone(),
            item.payload_schema_version,
        ));
    }
    if item.payload_schema_version != 1 {
        return Err(format!(
            "legacy linkmemo memo requires payload_schema_version 1, got {}",
            item.payload_schema_version
        ));
    }
    let body = item
        .payload
        .get("body")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "legacy linkmemo memo has no body string".to_string())?;
    Ok(("memo".into(), serde_json::json!({ "body": body }), 1))
}

fn record_skipped_orphan(summary: &mut ImportSummary, item: &ItemExport) {
    summary.failures.push(ImportFailure {
        entity: "item".into(),
        id: item.id.0.clone(),
        module_id: Some(item.module_id.clone()),
        reason: "parent project was neither inserted nor preexisting".into(),
    });
}

/// `data-model.md` §6.2 / §8.2 トリガ参照: search_text は `title` / `tags JSON` /
/// `module.index_text(payload)` をスペース区切りで連結した形 (FTS5 が自前で
/// トークナイズする)。
/// import JSON のタイムスタンプを `JST_ISO8601` (`YYYY-MM-DDTHH:MM:SS.sss+09:00`、ADR-0005) に揃える。
///
/// - すでに `JST_ISO8601` → そのまま
/// - 他のオフセット / 精度の RFC 3339 (手編集や他ツール由来) → 同じ時刻を JST の 29 文字形式へ変換
/// - それ以外 → エラー (辞書順ソートが壊れるため、そのままは入れない)
fn normalize_import_timestamp(value: &str) -> Result<String, String> {
    if parse_jst_iso8601(value).is_ok() {
        return Ok(value.to_string());
    }
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|dt| format_jst_iso8601(&dt))
        .map_err(|error| format!("invalid timestamp {value:?}: {error}"))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use serde_json::json;

    use crate::exchange::{
        ExportData, ExportScope, ItemExport, ProjectExport, ProjectWithItems,
        CURRENT_EXPORT_SCHEMA_VERSION,
    };
    use crate::module::{ModuleBackend, ModuleError};
    use crate::storage::{ItemId, ProjectId, SqliteStorage, StorageService};

    use super::*;

    /// title / body 仕様のテスト用モジュール。`current` で payload version を可変に。
    struct PromptLikeModule {
        current: u32,
    }
    impl ModuleBackend for PromptLikeModule {
        fn id(&self) -> &'static str {
            "prompt"
        }
        fn current_payload_version(&self) -> u32 {
            self.current
        }
        fn upgrade_payload(
            &self,
            from: u32,
            mut payload: serde_json::Value,
        ) -> Result<serde_json::Value, ModuleError> {
            // テスト用: 1 → 2 で `version_marker` を 2 に書き換える upgrade を仮定
            if from == 1 {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("version_marker".into(), serde_json::Value::from(2));
                }
                Ok(payload)
            } else {
                Err(ModuleError::UnknownPayloadVersion(from))
            }
        }
        fn validate_payload(&self, payload: &serde_json::Value) -> Result<(), ModuleError> {
            if payload.get("body").is_some() {
                Ok(())
            } else {
                Err(ModuleError::ValidationFailed {
                    reason: "missing body".into(),
                })
            }
        }
        fn index_text(&self, payload: &serde_json::Value) -> String {
            payload
                .get("body")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        }
    }

    fn setup(
        current_payload_version: u32,
    ) -> (
        Arc<dyn StorageService>,
        HashMap<String, Arc<dyn ModuleBackend>>,
    ) {
        let storage: Arc<dyn StorageService> =
            Arc::new(SqliteStorage::open(":memory:").expect("open"));
        let module: Arc<dyn ModuleBackend> = Arc::new(PromptLikeModule {
            current: current_payload_version,
        });
        let mut map = HashMap::new();
        map.insert("prompt".to_string(), module);
        map.insert(
            "memo".to_string(),
            Arc::new(crate::modules::memo::MemoModule),
        );
        (storage, map)
    }

    fn data_with(projects: Vec<ProjectWithItems>) -> ExportData {
        ExportData {
            schema_version: CURRENT_EXPORT_SCHEMA_VERSION,
            exported_at: "2026-05-11T00:00:00.000+09:00".into(),
            app_version: "0.1.0".into(),
            scope: ExportScope::App,
            module_versions: BTreeMap::new(),
            projects,
        }
    }

    fn project(id: &str, name: &str) -> ProjectExport {
        ProjectExport {
            id: ProjectId::new(id),
            name: name.into(),
            description: None,
            position: 0,
            created_at: "2026-05-01T00:00:00.000+09:00".into(),
            updated_at: "2026-05-01T00:00:00.000+09:00".into(),
        }
    }

    fn item(id: &str, payload_schema_version: u32, payload: serde_json::Value) -> ItemExport {
        ItemExport {
            id: ItemId::new(id),
            module_id: "prompt".into(),
            title: format!("Title-{id}"),
            tags: vec!["t".into()],
            payload_schema_version,
            payload,
            position: 0,
            created_at: "2026-05-02T00:00:00.000+09:00".into(),
            updated_at: "2026-05-02T00:00:00.000+09:00".into(),
        }
    }

    #[test]
    fn parse_rejects_future_schema_version() {
        let json = r#"{
          "schema_version": 999,
          "exported_at": "2026-05-11T00:00:00.000+09:00",
          "app_version": "0.1.0",
          "scope": "app",
          "module_versions": {},
          "projects": []
        }"#;
        let err = parse_export_json(json).unwrap_err();
        let msg = format!("{err:?}");
        assert!(msg.contains("schema_version"));
    }

    #[test]
    fn parse_accepts_project_scope_with_exactly_one_project() {
        let mut data = data_with(vec![ProjectWithItems {
            project: project("p1", "Project 1"),
            items: vec![],
        }]);
        data.scope = ExportScope::Project;
        let json = serde_json::to_string(&data).unwrap();

        let parsed = parse_export_json(&json).unwrap();

        assert!(matches!(parsed.scope, ExportScope::Project));
        assert_eq!(parsed.projects.len(), 1);
    }

    #[test]
    fn parse_rejects_project_scope_without_exactly_one_project() {
        let mut data = data_with(vec![]);
        data.scope = ExportScope::Project;
        let error = parse_export_json(&serde_json::to_string(&data).unwrap()).unwrap_err();

        assert!(format!("{error:?}").contains("exactly one"));
    }

    #[test]
    fn imports_fresh_project_and_items() {
        let (storage, modules) = setup(1);
        let data = data_with(vec![ProjectWithItems {
            project: project("p1", "Project 1"),
            items: vec![item("i1", 1, json!({"body": "hello"}))],
        }]);
        let s = apply_import(&storage, &modules, &data);
        assert_eq!(s.projects_inserted, 1);
        assert_eq!(s.items_inserted, 1);
        assert_eq!(s.failures.len(), 0);
        // 実 DB にも入った
        let p = storage.get_project(&ProjectId::new("p1")).unwrap();
        assert_eq!(p.name, "Project 1");
    }

    #[test]
    fn imports_legacy_linkmemo_memo_as_memo_v1() {
        let (storage, modules) = setup(1);
        let legacy = ItemExport {
            module_id: "linkmemo".into(),
            title: "Legacy memo".into(),
            tags: vec!["old".into()],
            position: 7,
            ..item(
                "legacy-memo",
                1,
                json!({"type":"memo","target":null,"body":"searchable body"}),
            )
        };
        let summary = apply_import(
            &storage,
            &modules,
            &data_with(vec![ProjectWithItems {
                project: project("p1", "P"),
                items: vec![legacy],
            }]),
        );
        assert_eq!(summary.items_inserted, 1);
        let memo = storage
            .list_items("memo", &ProjectId::new("p1"), 100, 0)
            .unwrap();
        assert_eq!(memo.len(), 1);
        assert_eq!(memo[0].payload, json!({"body":"searchable body"}));
        assert!(storage
            .list_items("linkmemo", &ProjectId::new("p1"), 100, 0)
            .unwrap()
            .is_empty());
        let found = storage
            .search(
                &crate::storage::types::SearchScope::Project {
                    project_id: ProjectId::new("p1"),
                },
                "searchable",
                Some(&["memo".into()]),
                100,
                0,
            )
            .unwrap();
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn duplicate_project_id_skips_the_whole_project_subtree() {
        let (storage, modules) = setup(1);
        // 1 回目
        let data1 = data_with(vec![ProjectWithItems {
            project: project("p1", "Original"),
            items: vec![item("i1", 1, json!({"body": "a"}))],
        }]);
        apply_import(&storage, &modules, &data1);

        // 2 回目: 同 ID プロジェクト (skip 想定) に新規 item i2 がぶら下がる
        let data2 = data_with(vec![ProjectWithItems {
            project: project("p1", "Renamed (skipped)"),
            items: vec![item("i2", 1, json!({"body": "b"}))],
        }]);
        let s = apply_import(&storage, &modules, &data2);
        assert_eq!(s.projects_inserted, 0);
        assert_eq!(s.projects_skipped, 1);
        assert_eq!(s.items_inserted, 0);
        assert_eq!(s.items_skipped, 1);
        // プロジェクト名は元のまま (上書きされない)
        let p = storage.get_project(&ProjectId::new("p1")).unwrap();
        assert_eq!(p.name, "Original");
    }

    #[test]
    fn upgrades_payload_before_insert_when_export_was_older() {
        let (storage, modules) = setup(2); // 現行バージョンは 2
        let data = data_with(vec![ProjectWithItems {
            project: project("p1", "P"),
            items: vec![item("i1", 1, json!({"body": "x"}))], // version 1 で書かれている
        }]);
        let s = apply_import(&storage, &modules, &data);
        assert_eq!(s.items_inserted, 1);
        // 取り出して upgrade marker が乗っていることを確認
        let module: Arc<dyn ModuleBackend> = modules.get("prompt").cloned().unwrap();
        let got = storage
            .get_item_eager("prompt", &ItemId::new("i1"), module.as_ref())
            .unwrap();
        assert_eq!(got.payload_schema_version, 2);
        assert_eq!(
            got.payload.get("version_marker").and_then(|v| v.as_i64()),
            Some(2)
        );
    }

    #[test]
    fn future_payload_version_yields_item_failure_not_panic() {
        let (storage, modules) = setup(1); // current=1
        let data = data_with(vec![ProjectWithItems {
            project: project("p1", "P"),
            items: vec![item("i1", 99, json!({"body": "x"}))], // 未来版
        }]);
        let s = apply_import(&storage, &modules, &data);
        assert_eq!(s.projects_inserted, 1);
        assert_eq!(s.items_inserted, 0);
        assert_eq!(s.items_failed, 1);
        assert!(s.failures[0].reason.contains("newer"));
    }

    #[test]
    fn item_with_unknown_module_id_is_failed_not_aborted() {
        let (storage, modules) = setup(1);
        let bad_item = ItemExport {
            module_id: "no_such_module".into(),
            ..item("i1", 1, json!({"body": "x"}))
        };
        let good_item = item("i2", 1, json!({"body": "y"}));
        let data = data_with(vec![ProjectWithItems {
            project: project("p1", "P"),
            items: vec![bad_item, good_item],
        }]);
        let s = apply_import(&storage, &modules, &data);
        assert_eq!(s.items_inserted, 1);
        assert_eq!(s.items_failed, 1);
        assert!(s.failures[0].reason.contains("unknown module_id"));
    }

    #[test]
    fn item_failing_validate_is_recorded_but_others_continue() {
        let (storage, modules) = setup(1);
        let bad = item("i1", 1, json!({})); // body 無し → validate 失敗
        let good = item("i2", 1, json!({"body": "ok"}));
        let data = data_with(vec![ProjectWithItems {
            project: project("p1", "P"),
            items: vec![bad, good],
        }]);
        let s = apply_import(&storage, &modules, &data);
        assert_eq!(s.items_inserted, 1);
        assert_eq!(s.items_failed, 1);
        assert!(s.failures[0].reason.contains("validate"));
    }

    /// codex PR-Z P2 回帰: 衝突 ID + 空 name のレコードが来ても、id 衝突を
    /// 優先して **Skipped** として計上される。再インポート idempotency の根拠。
    #[test]
    fn project_with_duplicate_id_is_skipped_even_when_name_is_empty() {
        let (storage, modules) = setup(1);
        // 1 回目: 正常な name で投入
        apply_import(
            &storage,
            &modules,
            &data_with(vec![ProjectWithItems {
                project: project("p1", "Original"),
                items: vec![],
            }]),
        );

        // 2 回目: 同 ID で空 name (ファイル改ざん等)。validation_failed ではなく Skipped
        let bad_dup = ProjectExport {
            name: "".into(),
            ..project("p1", "ignored")
        };
        let s = apply_import(
            &storage,
            &modules,
            &data_with(vec![ProjectWithItems {
                project: bad_dup,
                items: vec![],
            }]),
        );
        assert_eq!(
            s.projects_skipped, 1,
            "duplicate id wins over empty-name validation"
        );
        assert_eq!(s.projects_failed, 0);
    }

    /// codex PR-Z P2 回帰 (item 版): 衝突 ID + 空 title でも Skipped で計上される。
    #[test]
    fn item_with_duplicate_id_is_skipped_even_when_title_is_empty() {
        let (storage, modules) = setup(1);
        // 1 回目: 正常な item を投入
        apply_import(
            &storage,
            &modules,
            &data_with(vec![ProjectWithItems {
                project: project("p1", "P"),
                items: vec![item("i1", 1, json!({"body": "ok"}))],
            }]),
        );

        // 2 回目: 別の新規 project 配下に同じ item ID + 空 title。
        // project 衝突ではなく items.id のグローバル衝突を直接通す。
        let bad_dup = ItemExport {
            title: "".into(),
            ..item("i1", 1, json!({"body": "ok"}))
        };
        let s = apply_import(
            &storage,
            &modules,
            &data_with(vec![ProjectWithItems {
                project: project("p2", "P2"),
                items: vec![bad_dup],
            }]),
        );
        assert_eq!(s.projects_inserted, 1);
        assert_eq!(
            s.items_skipped, 1,
            "duplicate id wins over empty-title validation"
        );
        assert_eq!(s.items_failed, 0);
    }

    /// codex PR-Y P1 回帰: 全件 skip / failed のみ (新規 INSERT 0 件) のスコープでは
    /// `normalize_item_positions` が走らず、`data_revision` も増えない。再 import を
    /// no-op として扱う冪等性の根拠。
    #[test]
    fn second_import_with_only_skipped_items_does_not_normalize_or_bump_revision() {
        let (storage, modules) = setup(1);
        let data = data_with(vec![ProjectWithItems {
            project: project("p1", "P"),
            items: vec![
                item("i1", 1, json!({"body": "a"})),
                item("i2", 1, json!({"body": "b"})),
            ],
        }]);

        // 1 回目: 全件 INSERT (+ normalize で position を 0..1 に詰める)
        apply_import(&storage, &modules, &data);
        let revision_after_first = storage.data_revision().unwrap();

        // 2 回目: 同じ JSON → 全件 skip。normalize が走らないので data_revision は変化しない
        let summary2 = apply_import(&storage, &modules, &data);
        assert_eq!(summary2.items_inserted, 0);
        assert_eq!(summary2.items_skipped, 2);
        assert_eq!(summary2.items_failed, 0);
        assert_eq!(
            storage.data_revision().unwrap(),
            revision_after_first,
            "no-op re-import must not bump data_revision (codex PR-Y P1 idempotency)"
        );
    }

    #[test]
    fn normalizes_rfc3339_timestamps_to_fixed_jst() {
        assert_eq!(
            normalize_import_timestamp("2026-05-01T00:00:00.000+09:00").unwrap(),
            "2026-05-01T00:00:00.000+09:00"
        );
        assert_eq!(
            normalize_import_timestamp("2026-01-01T00:00:00Z").unwrap(),
            "2026-01-01T09:00:00.000+09:00"
        );
        assert_eq!(
            normalize_import_timestamp("2026-01-01T09:30:00.123456+00:00").unwrap(),
            "2026-01-01T18:30:00.123+09:00"
        );
        assert!(normalize_import_timestamp("2026/01/01 00:00").is_err());
        assert!(normalize_import_timestamp("").is_err());
    }

    #[test]
    fn imports_utc_timestamps_as_jst_and_rejects_unparseable_ones() {
        let (storage, modules) = setup(1);
        let mut utc_project = project("p1", "UTC");
        utc_project.created_at = "2026-01-01T00:00:00Z".into();
        let mut good = item("i1", 1, json!({"body": "ok"}));
        good.updated_at = "2026-01-02T00:00:00Z".into();
        let mut bad = item("i2", 1, json!({"body": "bad"}));
        bad.created_at = "yesterday".into();
        let data = data_with(vec![ProjectWithItems {
            project: utc_project,
            items: vec![good, bad],
        }]);

        let s = apply_import(&storage, &modules, &data);
        assert_eq!(s.projects_inserted, 1);
        assert_eq!(s.items_inserted, 1);
        assert_eq!(s.items_failed, 1);
        assert_eq!(s.failures[0].id, "i2");

        let p = storage.get_project(&ProjectId::new("p1")).unwrap();
        assert_eq!(p.created_at, "2026-01-01T09:00:00.000+09:00");
        let items = storage
            .list_items("prompt", &ProjectId::new("p1"), 10, 0)
            .unwrap();
        assert_eq!(items[0].updated_at, "2026-01-02T09:00:00.000+09:00");
    }

    #[test]
    fn project_with_bad_timestamp_fails_but_duplicate_id_is_still_skipped() {
        let (storage, modules) = setup(1);
        let mut bad = project("p1", "Bad");
        bad.updated_at = "not a time".into();
        let s = apply_import(
            &storage,
            &modules,
            &data_with(vec![ProjectWithItems {
                project: bad.clone(),
                items: vec![],
            }]),
        );
        assert_eq!(s.projects_failed, 1);
        assert!(storage.get_project(&ProjectId::new("p1")).is_err());

        // 既存 ID なら不正な時刻でも従来どおり skip (再 import の冪等性)
        apply_import(
            &storage,
            &modules,
            &data_with(vec![ProjectWithItems {
                project: project("p1", "Original"),
                items: vec![],
            }]),
        );
        let s = apply_import(
            &storage,
            &modules,
            &data_with(vec![ProjectWithItems {
                project: bad,
                items: vec![],
            }]),
        );
        assert_eq!((s.projects_skipped, s.projects_failed), (1, 0));
    }

    /// import でも通常の作成と同じ search_text を作る (空タグで二重空白にならない)。
    #[test]
    fn imported_search_text_matches_the_regular_builder() {
        let sqlite = Arc::new(SqliteStorage::open(":memory:").expect("open"));
        let storage: Arc<dyn StorageService> = Arc::clone(&sqlite) as Arc<dyn StorageService>;
        let (_, modules) = setup(1);
        let mut untagged = item("i1", 1, json!({"body": "module body"}));
        untagged.tags = vec![];
        let data = data_with(vec![ProjectWithItems {
            project: project("p1", "Project 1"),
            items: vec![untagged],
        }]);
        let summary = apply_import(&storage, &modules, &data);
        assert_eq!(summary.items_inserted, 1);

        let search_text: String = sqlite
            .with_conn(|conn| {
                conn.query_row("SELECT search_text FROM items WHERE id = 'i1'", [], |row| {
                    row.get(0)
                })
                .map_err(AppError::from)
            })
            .unwrap();
        let imported = &data.projects[0].items[0];
        assert_eq!(
            search_text,
            build_search_text(&imported.title, &imported.tags, "module body")
        );
        assert!(!search_text.contains("  "), "{search_text:?}");
    }
}
