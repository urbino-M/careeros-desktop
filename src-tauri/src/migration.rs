use crate::models::MigrationReport;
use crate::paths::AppPaths;
use anyhow::{bail, Context, Result};
use chrono::Utc;
use rusqlite::{backup::Backup, params, Connection, OpenFlags, OptionalExtension, Transaction};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const LEGACY_FOUNDATION_SCHEMA: &str =
    include_str!("../migrations/0001_legacy_foundation.sql");
const NATIVE_MIGRATION: &str = include_str!("../migrations/0008_native_desktop.sql");
const REPLY_ROUTING_MIGRATION: &str = include_str!("../migrations/0009_reply_routing_and_submission_status.sql");
const RESPONSES_PROVIDERS_MIGRATION: &str = include_str!("../migrations/0010_responses_model_providers.sql");
const SCHEDULER_LEASES_MIGRATION: &str = include_str!("../migrations/0011_scheduler_leases.sql");
const LATEST_NATIVE_SCHEMA_VERSION: i64 = 19;

pub fn initialize(paths: &AppPaths) -> Result<MigrationReport> {
    initialize_with_legacy_root(paths, None)
}

fn initialize_with_legacy_root(
    paths: &AppPaths,
    legacy_root: Option<&Path>,
) -> Result<MigrationReport> {
    paths.ensure()?;
    let mut imported = false;
    let mut created_fresh = false;
    let mut source_hash = None;
    let mut source_hash_after = None;
    let mut backup_path = None;

    if !paths.database.exists() {
        if let Some(root) = legacy_root {
            let source_db = root.join("data/postdoc.db");
            let before = sha256_file(&source_db)?;
            source_hash = Some(before.clone());

            let staging = paths.database.with_extension("sqlite3.importing");
            snapshot_sqlite(&source_db, &staging)?;
            fs::rename(&staging, &paths.database)?;
            copy_tree_if_missing(&root.join("generated"), &paths.generated)?;
            copy_tree_if_missing(&root.join("profile"), &paths.profile)?;
            copy_tree_if_missing(&root.join("data/job_logs"), &paths.logs.join("legacy-jobs"))?;

            let after = sha256_file(&source_db)?;
            source_hash_after = Some(after.clone());
            // The old Streamlit worker may still be writing while the native app
            // takes its SQLite online backup. The source is opened read-only, so
            // a changed hash here means an external writer advanced the old app;
            // the online-backup snapshot itself remains transactionally valid.
            imported = true;
        } else {
            create_fresh_database(&paths.database)?;
            created_fresh = true;
        }
    }

    if !created_fresh {
        let backup = backup_before_native_migration(paths)?;
        if let Some(path) = backup {
            backup_path = Some(path.display().to_string());
        }
    }

    let mut conn = open_migration_connection(&paths.database)?;
    apply_native_schema(&mut conn)?;
    migrate_contact_targets(&mut conn)?;
    // The first pass creates native tables. Contact targets are derived next;
    // rerunning the idempotent SQL now populates target-scoped artifacts,
    // replies, revisions, approvals, and checklists from those targets.
    apply_native_schema(&mut conn)?;
    crate::typst::migrate_typst_sources(paths)?;
    validate_core_counts(&conn, imported)?;

    let report = collect_report(
        &conn,
        imported,
        legacy_root,
        source_hash,
        source_hash_after,
        backup_path,
    )?;
    record_audit(&conn, &report)?;
    Ok(report)
}

fn create_fresh_database(path: &Path) -> Result<()> {
    let staging = path.with_extension("sqlite3.initializing");
    if staging.exists() {
        fs::remove_file(&staging)
            .with_context(|| format!("无法清理未完成的新数据库 {}", staging.display()))?;
    }
    let mut conn = Connection::open(&staging)
        .with_context(|| format!("无法创建新数据库 {}", staging.display()))?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    {
        let tx = conn.transaction()?;
        tx.execute_batch(LEGACY_FOUNDATION_SCHEMA)?;
        tx.commit()?;
    }
    drop(conn);
    fs::rename(&staging, path).with_context(|| format!("无法启用新数据库 {}", path.display()))?;
    Ok(())
}

fn snapshot_sqlite(source: &Path, destination: &Path) -> Result<()> {
    if destination.exists() {
        fs::remove_file(destination)?;
    }
    let source_conn = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).with_context(|| format!("无法以只读方式打开旧数据库 {}", source.display()))?;
    source_conn.busy_timeout(std::time::Duration::from_secs(10))?;
    let mut destination_conn = Connection::open(destination)
        .with_context(|| format!("无法建立迁移副本 {}", destination.display()))?;
    {
        let backup = Backup::new(&source_conn, &mut destination_conn)?;
        backup.run_to_completion(128, std::time::Duration::from_millis(10), None)?;
    }
    destination_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    drop(destination_conn);
    drop(source_conn);
    Ok(())
}

fn open_migration_connection(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    Ok(conn)
}

fn backup_before_native_migration(paths: &AppPaths) -> Result<Option<PathBuf>> {
    let conn = Connection::open(&paths.database)?;
    let has_migration_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='native_schema_migrations')",
            [],
            |row| row.get(0),
        )?;
    let current_version = if has_migration_table {
        conn.query_row(
            "SELECT COALESCE(MAX(version),0) FROM native_schema_migrations",
            [],
            |row| row.get::<_, i64>(0),
        )?
    } else {
        0
    };
    drop(conn);
    if current_version >= LATEST_NATIVE_SCHEMA_VERSION {
        return Ok(None);
    }

    let timestamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let label = if current_version >= 8 {
        format!("schema-v{current_version}-before-v{LATEST_NATIVE_SCHEMA_VERSION}")
    } else {
        "schema-v7-before-native".into()
    };
    let destination = paths
        .backups
        .join(format!("{label}-{timestamp}.sqlite3"));
    snapshot_sqlite(&paths.database, &destination)?;
    Ok(Some(destination))
}

fn apply_native_schema(conn: &mut Connection) -> Result<()> {
    {
        let tx = conn.transaction()?;
        tx.execute_batch(NATIVE_MIGRATION)?;
        tx.execute(
            "INSERT OR IGNORE INTO native_schema_migrations(version, name) VALUES(8, 'native-desktop-foundation')",
            [],
        )?;
        tx.commit()?;
    }
    apply_reply_routing_schema(conn)?;
    apply_responses_provider_schema(conn)?;
    apply_scheduler_leases_schema(conn)?;
    apply_discovery_material_schema(conn)?;
    apply_contact_status_version_schema(conn)?;
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=14)", [], |r| r.get(0))?;
    if !applied {
        tx.execute_batch(include_str!("../migrations/0014_opportunity_shelving.sql"))?;
        tx.execute("INSERT INTO native_schema_migrations(version,name) VALUES(14,'opportunity-shelving')", [])?;
    }
    tx.commit()?;
    apply_integration_schema(conn)?;
    apply_current_models(conn)?;
    apply_interview_schema(conn)?;
    apply_complete_interview_schema(conn)?;
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=19)",
        [], |row| row.get(0),
    )?;
    if !applied {
        tx.execute_batch(include_str!("../migrations/0019_astra_63.sql"))?;
        tx.execute("INSERT INTO native_schema_migrations(version,name) VALUES(19,'astra-6.3')", [])?;
    }
    tx.commit()?;
    Ok(())
}

fn apply_complete_interview_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=18)", [], |row| row.get(0))?;
    if !applied {
        tx.execute_batch(include_str!("../migrations/0018_interview_complete.sql"))?;
        tx.execute("INSERT INTO native_schema_migrations(version,name) VALUES(18,'interview-complete')", [])?;
    }
    tx.commit()?;
    Ok(())
}

fn apply_interview_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=17)",
        [], |row| row.get(0),
    )?;
    if !applied {
        tx.execute_batch(include_str!("../migrations/0017_interview_workspace.sql"))?;
        tx.execute("INSERT INTO native_schema_migrations(version,name) VALUES(17,'interview-workspace')", [])?;
    }
    tx.commit()?;
    Ok(())
}

fn apply_current_models(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=16)", [], |r| r.get(0))?;
    if !applied {
        tx.execute_batch(include_str!("../migrations/0016_current_models.sql"))?;
        tx.execute("INSERT INTO native_schema_migrations(version,name) VALUES(16,'current-model-catalog')", [])?;
    }
    tx.commit()?;
    Ok(())
}

// v12 was released on two branches with different meanings. Keep its original
// ledger entry intact; v15 converges the physical schema without replaying DDL.
fn apply_integration_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=15)", [], |r| r.get(0))?;
    if !applied {
        for (table, column, ddl) in [
            ("opportunities", "verification_status", "ALTER TABLE opportunities ADD COLUMN verification_status TEXT NOT NULL DEFAULT 'verified'"),
            ("opportunities", "source_channel", "ALTER TABLE opportunities ADD COLUMN source_channel TEXT NOT NULL DEFAULT 'web_ats'"),
            ("opportunities", "source_backend", "ALTER TABLE opportunities ADD COLUMN source_backend TEXT NOT NULL DEFAULT 'legacy'"),
            ("native_source_evidence", "source_channel", "ALTER TABLE native_source_evidence ADD COLUMN source_channel TEXT NOT NULL DEFAULT 'web_ats'"),
            ("native_source_evidence", "backend", "ALTER TABLE native_source_evidence ADD COLUMN backend TEXT NOT NULL DEFAULT 'legacy'"),
        ] {
            let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)", params![table,column], |r| r.get(0))?;
            if !exists { tx.execute_batch(ddl)?; }
        }
        tx.execute_batch(include_str!("../migrations/0015_reconcile_branch_schemas.sql"))?;
    }
    tx.commit()?;
    Ok(())
}

fn apply_reply_routing_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=9)",
        [],
        |row| row.get(0),
    )?;
    if !applied {
        tx.execute_batch(REPLY_ROUTING_MIGRATION)?;
        tx.execute(
            "INSERT INTO native_schema_migrations(version,name) VALUES(9,'reply-routing-and-submission-status')",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn apply_responses_provider_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=10)",
        [],
        |row| row.get(0),
    )?;
    if !applied {
        tx.execute_batch(RESPONSES_PROVIDERS_MIGRATION)?;
        tx.execute(
            "INSERT INTO native_schema_migrations(version,name) VALUES(10,'responses-model-providers')",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn apply_scheduler_leases_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=11)",
        [],
        |row| row.get(0),
    )?;
    if !applied {
        tx.execute_batch(SCHEDULER_LEASES_MIGRATION)?;
        tx.execute(
            "INSERT INTO native_schema_migrations(version,name) VALUES(11,'scheduler-leases')",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn apply_discovery_material_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=12)", [], |row| row.get(0),
    )?;
    let remote_v12: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=12 AND name='search-channels-and-verification')", [], |r| r.get(0))?;
    let material_columns: i64 = tx.query_row("SELECT COUNT(*) FROM pragma_table_info('contact_targets_v2') WHERE name IN ('material_status','material_error')", [], |r| r.get(0))?;
    if !applied || (remote_v12 && material_columns == 0) {
        tx.execute_batch(include_str!("../migrations/0012_discovery_material_state.sql"))?;
        if !applied {
            tx.execute("INSERT INTO native_schema_migrations(version,name) VALUES(12,'discovery-material-state')", [])?;
        }
    } else if material_columns != 2 {
        bail!("数据库 v12 结构不完整，停止升级并保留迁移前备份")
    }
    tx.commit()?;
    Ok(())
}

fn apply_contact_status_version_schema(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let applied: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM native_schema_migrations WHERE version=13)", [], |row| row.get(0))?;
    if !applied {
        tx.execute_batch(include_str!("../migrations/0013_contact_status_version.sql"))?;
        tx.execute("INSERT INTO native_schema_migrations(version,name) VALUES(13,'contact-status-version')", [])?;
    }
    tx.commit()?;
    Ok(())
}

fn migrate_contact_targets(conn: &mut Connection) -> Result<()> {
    let existing: i64 = conn.query_row("SELECT COUNT(*) FROM contact_targets_v2", [], |row| row.get(0))?;
    if existing > 0 {
        return Ok(());
    }

    let tx = conn.transaction()?;
    migrate_application_defaults(&tx)?;
    apply_legacy_contact_overrides(&tx)?;
    tx.commit()?;
    Ok(())
}

fn migrate_application_defaults(tx: &Transaction<'_>) -> Result<()> {
    let mut statement = tx.prepare(
        "SELECT a.id,
                a.opportunity_id,
                a.pi_id,
                a.status,
                a.contacted_at,
                a.replied_at,
                a.follow_up_at,
                COALESCE(p.name, o.organization, '未命名联系人'),
                p.email,
                COALESCE(o.organization, p.institution, '未知机构'),
                COALESCE(o.title, '未命名机会'),
                COALESCE(o.fit_score, 0),
                o.source_url,
                a.created_at,
                a.updated_at
         FROM applications a
         LEFT JOIN opportunities o ON o.id = a.opportunity_id
         LEFT JOIN pis p ON p.id = COALESCE(a.pi_id, o.pi_id)
         ORDER BY a.created_at, a.id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, Option<String>>(8)?,
            row.get::<_, String>(9)?,
            row.get::<_, String>(10)?,
            row.get::<_, f64>(11)?,
            row.get::<_, Option<String>>(12)?,
            row.get::<_, String>(13)?,
            row.get::<_, String>(14)?,
        ))
    })?;

    for row in rows {
        let (
            application_id,
            opportunity_id,
            pi_id,
            legacy_status,
            contacted_at,
            replied_at,
            follow_up_at,
            name,
            email,
            organization,
            title,
            fit_score,
            source_url,
            created_at,
            updated_at,
        ) = row?;

        let normalized_name = normalize_person(&name);
        let normalized_email = email.as_deref().map(normalize_email);
        let identity = contact_identity(
            opportunity_id.as_deref(),
            source_url.as_deref(),
            normalized_email.as_deref(),
            &normalized_name,
            &organization,
            &title,
        );

        if legacy_status == "closed" {
            tx.execute(
                "INSERT OR IGNORE INTO dedupe_tombstones(id, entity_type, identity_key, reason, source_id)
                 VALUES(?1, 'contact_target', ?2, 'legacy_closed', ?3)",
                params![format!("tombstone:{application_id}"), identity, application_id],
            )?;
            continue;
        }

        let status = map_application_status(&legacy_status);
        tx.execute(
            "INSERT INTO contact_targets_v2(
                id, application_id, opportunity_id, pi_id, name, normalized_name,
                email, normalized_email, organization, title, fit_score, priority,
                status, source_url, identity_key, contacted_at, replied_at, follow_up_at,
                created_at, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 100,
                      ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            params![
                format!("target:{application_id}"),
                application_id,
                opportunity_id,
                pi_id,
                name,
                normalized_name,
                email,
                normalized_email,
                organization,
                title,
                fit_score,
                status,
                source_url,
                identity,
                contacted_at,
                replied_at,
                follow_up_at,
                created_at,
                updated_at,
            ],
        )?;
    }
    Ok(())
}

fn apply_legacy_contact_overrides(tx: &Transaction<'_>) -> Result<()> {
    let has_table: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='application_contact_targets')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(());
    }

    let mut statement = tx.prepare(
        "SELECT id, application_id, name, email, organization, title, fit_score, priority,
                status, source_url, contacted_at, replied_at, promoted_application_id,
                created_at, updated_at
         FROM application_contact_targets
         ORDER BY created_at, id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<f64>>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, String>(8)?,
            row.get::<_, Option<String>>(9)?,
            row.get::<_, Option<String>>(10)?,
            row.get::<_, Option<String>>(11)?,
            row.get::<_, Option<String>>(12)?,
            row.get::<_, String>(13)?,
            row.get::<_, String>(14)?,
        ))
    })?;

    for row in rows {
        let (
            source_id,
            parent_application_id,
            name,
            email,
            organization,
            title,
            fit_score,
            priority,
            legacy_status,
            source_url,
            contacted_at,
            replied_at,
            promoted_application_id,
            created_at,
            updated_at,
        ) = row?;
        let target_application_id = promoted_application_id
            .as_deref()
            .unwrap_or(parent_application_id.as_str());
        let normalized_name = normalize_person(&name);
        let normalized_email = email.as_deref().map(normalize_email);

        let base: Option<(Option<String>, Option<String>, String, String)> = tx
            .query_row(
                "SELECT opportunity_id, pi_id, organization, title
                 FROM contact_targets_v2 WHERE application_id = ?1 LIMIT 1",
                [target_application_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let (opportunity_id, pi_id, base_org, base_title) = base.unwrap_or((None, None, String::new(), String::new()));
        let organization = organization.filter(|value| !value.trim().is_empty()).unwrap_or(base_org);
        let title = title.filter(|value| !value.trim().is_empty()).unwrap_or(base_title);
        let identity = contact_identity(
            opportunity_id.as_deref(),
            source_url.as_deref(),
            normalized_email.as_deref(),
            &normalized_name,
            &organization,
            &title,
        );

        if legacy_status == "closed" {
            tx.execute(
                "DELETE FROM contact_targets_v2 WHERE application_id = ?1",
                [target_application_id],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO dedupe_tombstones(id, entity_type, identity_key, reason, source_id)
                 VALUES(?1, 'contact_target', ?2, 'legacy_closed', ?3)",
                params![format!("tombstone:{source_id}"), identity, source_id],
            )?;
            continue;
        }

        let status = map_contact_status(&legacy_status);
        let existing_id: Option<String> = tx
            .query_row(
                "SELECT id FROM contact_targets_v2 WHERE application_id = ?1 LIMIT 1",
                [target_application_id],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(existing_id) = existing_id {
            tx.execute(
                "UPDATE contact_targets_v2
                 SET name=?2, normalized_name=?3, email=?4, normalized_email=?5,
                     organization=?6, title=?7, fit_score=COALESCE(?8, fit_score),
                     priority=?9, status=?10, source_url=COALESCE(?11, source_url),
                     identity_key=?12, source_contact_target_id=?13,
                     contacted_at=COALESCE(?14, contacted_at),
                     replied_at=COALESCE(?15, replied_at), updated_at=?16
                 WHERE id=?1",
                params![
                    existing_id,
                    name,
                    normalized_name,
                    email,
                    normalized_email,
                    organization,
                    title,
                    fit_score,
                    priority,
                    status,
                    source_url,
                    identity,
                    source_id,
                    contacted_at,
                    replied_at,
                    updated_at,
                ],
            )?;
        } else {
            tx.execute(
                "INSERT INTO contact_targets_v2(
                    id, application_id, opportunity_id, pi_id, name, normalized_name,
                    email, normalized_email, organization, title, fit_score, priority,
                    status, source_url, identity_key, source_contact_target_id,
                    contacted_at, replied_at, created_at, updated_at
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                          ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                params![
                    format!("target:{source_id}"),
                    target_application_id,
                    opportunity_id,
                    pi_id,
                    name,
                    normalized_name,
                    email,
                    normalized_email,
                    organization,
                    title,
                    fit_score,
                    priority,
                    status,
                    source_url,
                    identity,
                    source_id,
                    contacted_at,
                    replied_at,
                    created_at,
                    updated_at,
                ],
            )?;
        }
    }
    Ok(())
}

fn map_application_status(value: &str) -> &'static str {
    match value {
        "contacted" => "contacted",
        "replied" => "replied",
        "follow_up" => "follow_up",
        _ => "ready_to_contact",
    }
}

fn map_contact_status(value: &str) -> &'static str {
    match value {
        "contacted" => "contacted",
        "replied" => "replied",
        _ => "ready_to_contact",
    }
}

fn normalize_email(value: &str) -> String {
    value.trim().to_lowercase()
}

fn normalize_person(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|character| character.is_alphanumeric())
        .collect()
}

fn normalize_text(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .map(|character| if character.is_alphanumeric() { character } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

fn contact_identity(
    opportunity_id: Option<&str>,
    source_url: Option<&str>,
    email: Option<&str>,
    normalized_name: &str,
    organization: &str,
    title: &str,
) -> String {
    let opportunity = opportunity_id
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| source_url.filter(|value| !value.trim().is_empty()).map(normalize_text))
        .unwrap_or_else(|| format!("{}:{}", normalize_text(organization), normalize_text(title)));
    let contact = email
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| normalized_name.to_owned());
    format!("{opportunity}::{contact}")
}

fn validate_core_counts(conn: &Connection, imported: bool) -> Result<()> {
    if imported {
        let counts = [
            ("applications", 24_i64),
            ("opportunities", 27_i64),
            ("jobs", 80_i64),
            ("artifact_revisions", 102_i64),
            ("gmail_drafts", 18_i64),
        ];
        for (table, expected_minimum) in counts {
            let count: i64 =
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })?;
            if count < expected_minimum {
                bail!("{table} 迁移数量异常：{count}，预期至少 {expected_minimum}")
            }
        }
    }
    let invalid: i64 = conn.query_row(
        "SELECT COUNT(*) FROM contact_targets_v2
         WHERE archived_at IS NULL
           AND status NOT IN ('ready_to_contact','contacted','replied','follow_up')",
        [],
        |row| row.get(0),
    )?;
    if invalid != 0 {
        bail!("发现 {invalid} 条非法联系状态")
    }
    Ok(())
}

fn collect_report(
    conn: &Connection,
    imported: bool,
    legacy_root: Option<&Path>,
    source_sha256: Option<String>,
    source_sha256_after: Option<String>,
    backup_path: Option<String>,
) -> Result<MigrationReport> {
    let count = |table: &str| -> Result<i64> {
        Ok(conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))?)
    };
    Ok(MigrationReport {
        imported,
        legacy_root: legacy_root.map(|path| path.display().to_string()),
        source_sha256,
        source_sha256_after,
        backup_path,
        applications: count("applications")?,
        opportunities: count("opportunities")?,
        legacy_jobs: count("jobs")?,
        revisions: count("artifact_revisions")?,
        gmail_drafts: count("gmail_drafts")?,
        active_targets: conn.query_row(
            "SELECT COUNT(*) FROM contact_targets_v2 WHERE archived_at IS NULL",
            [],
            |row| row.get(0),
        )?,
        hidden_tombstones: count("dedupe_tombstones")?,
    })
}

fn record_audit(conn: &Connection, report: &MigrationReport) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS native_migration_audit (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_sha256 TEXT,
            source_sha256_after TEXT,
            report_json TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
        );",
    )?;
    conn.execute(
        "INSERT INTO native_migration_audit(source_sha256, source_sha256_after, report_json)
         SELECT ?1, ?2, ?3
         WHERE NOT EXISTS (SELECT 1 FROM native_migration_audit)",
        params![
            report.source_sha256,
            report.source_sha256_after,
            serde_json::to_string(report)?,
        ],
    )?;
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn copy_tree_if_missing(source: &Path, destination: &Path) -> Result<()> {
    if !source.exists() || destination.read_dir().map(|mut entries| entries.next().is_some()).unwrap_or(false) {
        return Ok(());
    }
    for entry in WalkDir::new(source) {
        let entry = entry?;
        let relative = entry.path().strip_prefix(source)?;
        let target = destination.join(relative);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target)?;
        } else if entry.file_name() != ".DS_Store" {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn identity_keeps_people_separate() {
        let a = contact_identity(Some("opportunity-1"), None, Some("a@example.com"), "person-a", "Org", "Role");
        let b = contact_identity(Some("opportunity-1"), None, Some("b@example.com"), "person-b", "Org", "Role");
        assert_ne!(a, b);
    }

    #[test]
    fn status_mapping_is_strict() {
        assert_eq!(map_application_status("ready_for_review"), "ready_to_contact");
        assert_eq!(map_application_status("contacted"), "contacted");
        assert_eq!(map_contact_status("to_contact"), "ready_to_contact");
    }

    #[test]
    fn schema_v9_adds_shelving_and_submission_status_idempotently() -> Result<()> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE native_schema_migrations(version INTEGER PRIMARY KEY,name TEXT NOT NULL);
             INSERT INTO native_schema_migrations(version,name) VALUES(8,'native-desktop-foundation');
             CREATE TABLE contact_targets_v2(
                 id TEXT PRIMARY KEY,
                 status TEXT NOT NULL,
                 archived_at TEXT,
                 updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );",
        )?;

        apply_reply_routing_schema(&mut conn)?;
        apply_reply_routing_schema(&mut conn)?;
        conn.execute("INSERT INTO contact_targets_v2(id,status) VALUES('target-1','replied')", [])?;
        let (submission_status, shelved_at): (String, Option<String>) = conn.query_row(
            "SELECT submission_status,shelved_at FROM contact_targets_v2 WHERE id='target-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(submission_status, "not_set");
        assert!(shelved_at.is_none());
        let version_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM native_schema_migrations WHERE version=9",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(version_count, 1);
        assert!(conn.execute(
            "UPDATE contact_targets_v2 SET submission_status='invalid' WHERE id='target-1'",
            [],
        ).is_err());
        Ok(())
    }

    #[test]
    fn schema_v10_adds_responses_provider_connection_fields_idempotently() -> Result<()> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE native_schema_migrations(version INTEGER PRIMARY KEY,name TEXT NOT NULL);
             INSERT INTO native_schema_migrations(version,name) VALUES(9,'reply-routing-and-submission-status');
             CREATE TABLE model_providers(
                 id TEXT PRIMARY KEY,
                 display_name TEXT NOT NULL,
                 adapter_kind TEXT NOT NULL,
                 connection_mode TEXT NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 0,
                 built_in INTEGER NOT NULL DEFAULT 0,
                 sort_order INTEGER NOT NULL DEFAULT 100,
                 created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                 updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );",
        )?;

        apply_responses_provider_schema(&mut conn)?;
        apply_responses_provider_schema(&mut conn)?;
        conn.execute(
            "INSERT INTO model_providers(id,display_name,adapter_kind,connection_mode,base_url)
             VALUES('relay-test','Relay','responses','native_responses','https://relay.example/v1')",
            [],
        )?;
        let (base_url, wire_api): (String, String) = conn.query_row(
            "SELECT base_url,wire_api FROM model_providers WHERE id='relay-test'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(base_url, "https://relay.example/v1");
        assert_eq!(wire_api, "responses");
        let version_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM native_schema_migrations WHERE version=10",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(version_count, 1);
        Ok(())
    }

    #[test]
    fn schema_v11_adds_scheduler_leases_and_active_key_uniqueness() -> Result<()> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE native_schema_migrations(version INTEGER PRIMARY KEY,name TEXT NOT NULL);
             INSERT INTO native_schema_migrations(version,name) VALUES(10,'responses-model-providers');
             CREATE TABLE native_jobs(
                 id TEXT PRIMARY KEY,
                 status TEXT NOT NULL DEFAULT 'queued'
             );",
        )?;

        apply_scheduler_leases_schema(&mut conn)?;
        apply_scheduler_leases_schema(&mut conn)?;
        conn.execute(
            "INSERT INTO native_jobs(id,status,active_key) VALUES('job-1','queued','material:target:cv')",
            [],
        )?;
        assert!(conn.execute(
            "INSERT INTO native_jobs(id,status,active_key) VALUES('job-2','running','material:target:cv')",
            [],
        ).is_err());
        conn.execute("UPDATE native_jobs SET status='completed' WHERE id='job-1'", [])?;
        conn.execute(
            "INSERT INTO native_jobs(id,status,active_key) VALUES('job-2','queued','material:target:cv')",
            [],
        )?;
        let (timeout_seconds, lease_owner): (i64, Option<String>) = conn.query_row(
            "SELECT timeout_seconds,lease_owner FROM native_jobs WHERE id='job-2'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(timeout_seconds, 3600);
        assert!(lease_owner.is_none());
        let version_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM native_schema_migrations WHERE version=11",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(version_count, 1);
        Ok(())
    }

    #[test]
    fn v12_status_migration_backs_up_and_is_idempotent() -> Result<()> {
        let temp=TempDir::new()?;
        let root=temp.path().to_path_buf();
        let paths=AppPaths { database:root.join("database/test.sqlite3"),generated:root.join("generated"),profile:root.join("profile"),
            workspaces:root.join("workspaces"),codex_home:root.join("codex"),backups:root.join("backups"),cache:root.join("cache"),
            logs:root.join("logs"),runtime:root.join("runtime"),data_root:root };
        paths.ensure()?;
        let mut conn=open_migration_connection(&paths.database)?;
        conn.execute_batch("CREATE TABLE native_schema_migrations(version INTEGER PRIMARY KEY,name TEXT);
            INSERT INTO native_schema_migrations VALUES(12,'v12');
            CREATE TABLE contact_targets_v2(id TEXT PRIMARY KEY,status TEXT,shelved_at TEXT);
            INSERT INTO contact_targets_v2 VALUES('old','replied','2026-01-01');
            CREATE TABLE native_jobs(payload_json TEXT,created_at TEXT,job_type TEXT);")?;
        let backup=backup_before_native_migration(&paths)?.context("expected backup")?;
        apply_contact_status_version_schema(&mut conn)?;
        apply_contact_status_version_schema(&mut conn)?;
        assert_eq!(conn.query_row("SELECT status_version FROM contact_targets_v2 WHERE id='old'",[],|row|row.get::<_,i64>(0))?,0);
        conn.execute("UPDATE contact_targets_v2 SET status='replied' WHERE id='old'",[])?;
        assert_eq!(conn.query_row("SELECT status_version FROM contact_targets_v2 WHERE id='old'",[],|row|row.get::<_,i64>(0))?,1);
        let snapshot=Connection::open(backup)?;
        assert_eq!(snapshot.query_row("SELECT shelved_at FROM contact_targets_v2 WHERE id='old'",[],|row|row.get::<_,String>(0))?,"2026-01-01");
        assert!(snapshot.prepare("SELECT status_version FROM contact_targets_v2").is_err());
        Ok(())
    }

    #[test]
    fn fresh_install_creates_empty_native_database_and_reopens() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().to_path_buf();
        let paths = AppPaths {
            database: root.join("database/careeros.sqlite3"),
            generated: root.join("generated"),
            profile: root.join("profile"),
            workspaces: root.join("workspaces"),
            codex_home: root.join("codex"),
            backups: root.join("backups"),
            cache: root.join("cache"),
            logs: root.join("logs"),
            runtime: root.join("runtime"),
            data_root: root,
        };

        let first = initialize_with_legacy_root(&paths, None)?;
        assert!(!first.imported);
        assert!(first.legacy_root.is_none());
        assert!(first.backup_path.is_none());
        assert_eq!(first.applications, 0);
        assert_eq!(first.opportunities, 0);
        assert_eq!(first.active_targets, 0);

        let conn = open_migration_connection(&paths.database)?;
        let schema_version: i64 = conn.query_row(
            "SELECT MAX(version) FROM native_schema_migrations",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(schema_version, LATEST_NATIVE_SCHEMA_VERSION);
        let foreign_key_violations: i64 =
            conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })?;
        assert_eq!(foreign_key_violations, 0);
        drop(conn);

        let dashboard = crate::db::dashboard(&paths.database, "postdoc")?;
        assert!(dashboard.metrics.iter().all(|metric| metric.value == 0));
        assert!(dashboard.regions.is_empty());
        assert!(dashboard.priority_targets.is_empty());
        assert!(crate::db::list_targets(&paths.database, "postdoc", None, None, None, 0, 20)?.is_empty());

        let second = initialize_with_legacy_root(&paths, None)?;
        assert!(!second.imported);
        assert_eq!(second.applications, 0);
        assert_eq!(second.active_targets, 0);
        Ok(())
    }

    #[test]
    fn v17_interview_upgrade_is_backed_up_preserves_old_data_and_is_idempotent() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().to_path_buf();
        let paths = AppPaths {
            database:root.join("database/careeros.sqlite3"),generated:root.join("generated"),profile:root.join("profile"),
            workspaces:root.join("workspaces"),codex_home:root.join("codex"),backups:root.join("backups"),cache:root.join("cache"),
            logs:root.join("logs"),runtime:root.join("runtime"),data_root:root,
        };
        initialize(&paths)?;
        let conn = open_migration_connection(&paths.database)?;
        conn.execute_batch("DROP TABLE native_interview_embeddings; DROP TABLE native_interview_questions; DROP TABLE native_interview_preferences;
            DELETE FROM native_schema_migrations WHERE version>=18;
            DROP TABLE native_interview_chunks; DROP TABLE native_interview_documents;
            DROP TABLE native_interview_sessions; DROP TABLE native_interview_profiles;
            DELETE FROM native_schema_migrations WHERE version=17;
            CREATE TABLE user_owned_history(id TEXT PRIMARY KEY,body TEXT NOT NULL);
            INSERT INTO user_owned_history VALUES('retained','do not rewrite this history');")?;
        fs::write(paths.generated.join("retained.pdf"),b"saved material version")?;
        drop(conn);
        let report = initialize(&paths)?;
        let backup = Connection::open(report.backup_path.context("v16 upgrade requires backup")?)?;
        assert_eq!(backup.query_row("SELECT MAX(version) FROM native_schema_migrations",[],|row|row.get::<_,i64>(0))?,16);
        assert_eq!(backup.query_row("SELECT body FROM user_owned_history WHERE id='retained'",[],|row|row.get::<_,String>(0))?,"do not rewrite this history");
        assert!(backup.prepare("SELECT id FROM native_interview_profiles").is_err());
        let conn = open_migration_connection(&paths.database)?;
        assert_eq!(conn.query_row("SELECT body FROM user_owned_history WHERE id='retained'",[],|row|row.get::<_,String>(0))?,"do not rewrite this history");
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM native_schema_migrations WHERE version=17",[],|row|row.get::<_,i64>(0))?,1);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM native_interview_profiles",[],|row|row.get::<_,i64>(0))?,0);
        assert!(initialize(&paths)?.backup_path.is_none());
        assert_eq!(fs::read(paths.generated.join("retained.pdf"))?,b"saved material version");
        Ok(())
    }

    #[test]
    fn v18_upgrade_preserves_v17_session_json_and_backs_up_the_old_schema() -> Result<()> {
        let temp=TempDir::new()?;let root=temp.path().to_path_buf();
        let paths=AppPaths {database:root.join("database/careeros.sqlite3"),generated:root.join("generated"),profile:root.join("profile"),workspaces:root.join("workspaces"),codex_home:root.join("codex"),backups:root.join("backups"),cache:root.join("cache"),logs:root.join("logs"),runtime:root.join("runtime"),data_root:root};
        initialize(&paths)?;
        let id=uuid::Uuid::new_v4().to_string();let profile_id=uuid::Uuid::new_v4().to_string();
        let old=serde_json::json!({"id":id,"title":"Retained v17 session","config":{"profileId":profile_id,"mode":"copilot","language":"en-US","domain":"research","providerId":"openai","model":"saved-model","reasoning":"low","knowledgeEnabled":false,"knowledgeFolder":null,"autoAnswer":false,"pauseMs":1200,"assistance":false,"systemPrompt":"","userPrompt":""},"profile":{"id":profile_id,"title":"Retained profile","role":"Engineer","company":"","companyContext":"","jobDescription":"","resume":"Original user facts","instructions":"","createdAt":"2026-10-16T00:00:00Z","updatedAt":"2026-10-16T00:00:00Z"},"createdAt":"2026-10-16T00:00:00Z","endedAt":null,"messages":[],"answers":[],"report":null}).to_string();
        let conn=open_migration_connection(&paths.database)?;
        conn.execute("INSERT INTO native_interview_sessions(id,title,mode,created_at,session_json,knowledge_snapshot_json) VALUES(?1,'Retained v17 session','copilot','2026-10-16T00:00:00Z',?2,'[]')",params![id,old])?;
        conn.execute_batch("DROP TABLE native_interview_embeddings;DROP TABLE native_interview_questions;DROP TABLE native_interview_preferences;DELETE FROM native_schema_migrations WHERE version>=18;")?;drop(conn);
        let report=initialize(&paths)?;
        let backup=Connection::open(report.backup_path.context("v18 requires backup")?)?;
        assert_eq!(backup.query_row("SELECT MAX(version) FROM native_schema_migrations",[],|r|r.get::<_,i64>(0))?,17);
        assert_eq!(backup.query_row("SELECT session_json FROM native_interview_sessions WHERE id=?1",[&id],|r|r.get::<_,String>(0))?,old);
        let conn=open_migration_connection(&paths.database)?;
        assert_eq!(conn.query_row("SELECT session_json FROM native_interview_sessions WHERE id=?1",[&id],|r|r.get::<_,String>(0))?,old);
        assert_eq!(crate::interview::get_session(&paths,&id)?.profile.resume,"Original user facts");
        assert_eq!(crate::interview::get_session(&paths,&id)?.config.response_mode(),"manual");
        assert!(initialize(&paths)?.backup_path.is_none());Ok(())
    }

    #[test]
    fn branch_schemas_converge_with_backup_without_rewriting_history() -> Result<()> {
        for variant in ["v11", "local12", "local13", "local14", "remote12"] {
            let temp = TempDir::new()?;
            let root = temp.path().to_path_buf();
            let paths = AppPaths { database:root.join("database/test.sqlite3"),generated:root.join("generated"),profile:root.join("profile"),
                workspaces:root.join("workspaces"),codex_home:root.join("codex"),backups:root.join("backups"),cache:root.join("cache"),
                logs:root.join("logs"),runtime:root.join("runtime"),data_root:root };
            paths.ensure()?;
            let mut conn = open_migration_connection(&paths.database)?;
            conn.execute_batch(LEGACY_FOUNDATION_SCHEMA)?;
            conn.execute_batch(NATIVE_MIGRATION)?;
            conn.execute("INSERT INTO native_schema_migrations(version,name) VALUES(8,'native-desktop-foundation')", [])?;
            apply_reply_routing_schema(&mut conn)?;
            apply_responses_provider_schema(&mut conn)?;
            apply_scheduler_leases_schema(&mut conn)?;
            if variant.starts_with("local") { apply_discovery_material_schema(&mut conn)?; }
            if matches!(variant,"local13"|"local14") { apply_contact_status_version_schema(&mut conn)?; }
            if variant == "local14" {
                conn.execute_batch(include_str!("../migrations/0014_opportunity_shelving.sql"))?;
                conn.execute("INSERT INTO native_schema_migrations(version,name) VALUES(14,'opportunity-shelving')", [])?;
            }
            if variant == "remote12" {
                conn.execute_batch(include_str!("../migrations/0012_search_channels.sql"))?;
                conn.execute("INSERT INTO native_schema_migrations(version,name) VALUES(12,'search-channels-and-verification')", [])?;
            }
            conn.execute_batch("INSERT INTO opportunities(id,title,organization,opportunity_type) VALUES('opp','Saved role','University','advertised_position');
                INSERT INTO applications(id,opportunity_id,cv_path) VALUES('app','opp','generated/original.pdf');
                INSERT INTO contact_targets_v2(id,application_id,opportunity_id,name,normalized_name,organization,title,identity_key,status,shelved_at,submission_status)
                VALUES('contact','app','opp','Original Contact','originalcontact','University','Saved role','stable-key','replied','2026-01-01','submitted');
                INSERT INTO native_source_evidence(id,entity_type,entity_id,title,url,checked_at) VALUES('source','opportunity','opp','Evidence','https://example.edu/job','2026-01-01');")?;
            if variant.starts_with("local") { conn.execute("UPDATE contact_targets_v2 SET material_status='pending',material_error='retained error'", [])?; }
            if variant == "local14" { conn.execute("UPDATE opportunities SET shelved_at='2026-01-02'", [])?; }
            if variant == "remote12" {
                conn.execute("UPDATE opportunities SET verification_status='unverified',source_channel='linkedin',source_backend='codex_web_search'", [])?;
                conn.execute("UPDATE native_source_evidence SET source_channel='linkedin',backend='codex_web_search'", [])?;
            }
            let historical: Vec<(i64,String)> = conn.prepare("SELECT version,name FROM native_schema_migrations ORDER BY version")?
                .query_map([],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<std::result::Result<_,_>>()?;
            let previous_version = historical.last().unwrap().0;
            drop(conn);
            fs::write(paths.generated.join("original.pdf"), b"unchanged artifact")?;
            let report = initialize(&paths).with_context(|| format!("upgrade {variant}"))?;
            let backup = report.backup_path.context("Existing database must have an upgrade backup")?;
            let saved = Connection::open(backup)?;
            assert_eq!(saved.query_row("SELECT MAX(version) FROM native_schema_migrations",[],|r|r.get::<_,i64>(0))?,previous_version);
            let conn = open_migration_connection(&paths.database)?;
            for (version,name) in historical {
                assert_eq!(conn.query_row("SELECT name FROM native_schema_migrations WHERE version=?1",[version],|r|r.get::<_,String>(0))?,name);
            }
            let state: (String,String,String,String) = conn.query_row("SELECT status,shelved_at,submission_status,identity_key FROM contact_targets_v2 WHERE id='contact'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
            assert_eq!(state,("replied".into(),"2026-01-01".into(),"submitted".into(),"stable-key".into()));
            if variant.starts_with("local") {
                assert_eq!(conn.query_row("SELECT material_error FROM contact_targets_v2 WHERE id='contact'",[],|r|r.get::<_,String>(0))?,"retained error");
            }
            if variant == "remote12" {
                assert_eq!(conn.query_row("SELECT verification_status FROM opportunities WHERE id='opp'",[],|r|r.get::<_,String>(0))?,"unverified");
                assert_eq!(conn.query_row("SELECT source_channel FROM native_source_evidence WHERE id='source'",[],|r|r.get::<_,String>(0))?,"linkedin");
            }
            assert_eq!(conn.query_row("SELECT MAX(version) FROM native_schema_migrations",[],|r|r.get::<_,i64>(0))?,LATEST_NATIVE_SCHEMA_VERSION);
            assert_eq!(conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check",[],|r|r.get::<_,i64>(0))?,0);
            let before:i64 = conn.query_row("SELECT status_version FROM contact_targets_v2 WHERE id='contact'",[],|r|r.get(0))?;
            conn.execute("UPDATE contact_targets_v2 SET status='follow_up' WHERE id='contact'", [])?;
            assert_eq!(conn.query_row("SELECT status_version FROM contact_targets_v2 WHERE id='contact'",[],|r|r.get::<_,i64>(0))?,before+1);
            drop(conn);
            assert!(initialize(&paths)?.backup_path.is_none(),"second upgrade must be a no-op");
            assert_eq!(fs::read(paths.generated.join("original.pdf"))?,b"unchanged artifact");
        }
        Ok(())
    }

    #[test]
    fn v19_adds_astra_once_without_changing_existing_selections() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().to_path_buf();
        let paths = AppPaths { database:root.join("database/test.sqlite3"),generated:root.join("generated"),profile:root.join("profile"),
            workspaces:root.join("workspaces"),codex_home:root.join("codex"),backups:root.join("backups"),cache:root.join("cache"),
            logs:root.join("logs"),runtime:root.join("runtime"),data_root:root };
        initialize(&paths)?;
        let conn = Connection::open(&paths.database)?;
        conn.execute_batch("DELETE FROM native_schema_migrations WHERE version=19;
            DELETE FROM provider_models WHERE id='openai:gpt-6.3-astra';
            UPDATE task_model_defaults SET model_id='openai:gpt-6.1-sol' WHERE task_type='full_search';
            INSERT INTO native_jobs(id,job_type,model_id,status) VALUES('saved','full_search','openai:gpt-5.6-sol','completed');")?;
        let before = serde_json::to_value(crate::db::task_defaults(&paths.database)?)?;
        drop(conn);
        let backup = Connection::open(initialize(&paths)?.backup_path.context("missing v18 backup")?)?;
        assert_eq!(backup.query_row("SELECT max(version) FROM native_schema_migrations",[],|r|r.get::<_,i64>(0))?,18);
        let providers = crate::db::providers(&paths.database)?;
        let astra = providers.iter().find(|p| p.id == "openai").unwrap().models.iter()
            .find(|m| m.id == "openai:gpt-6.3-astra").unwrap();
        assert!(astra.enabled && astra.supports_vision && astra.supports_tools);
        assert_eq!(astra.reasoning_levels, ["low","medium","high","xhigh","max","ultra"]);
        let conn = Connection::open(&paths.database)?;
        conn.execute("UPDATE provider_models SET enabled=0 WHERE id='openai:gpt-6.3-astra'", [])?;
        assert!(initialize(&paths)?.backup_path.is_none());
        assert_eq!(serde_json::to_value(crate::db::task_defaults(&paths.database)?)?, before);
        assert!(!conn.query_row("SELECT enabled FROM provider_models WHERE id='openai:gpt-6.3-astra'",[],|r|r.get::<_,bool>(0))?);
        assert_eq!(conn.query_row("SELECT model_id FROM native_jobs WHERE id='saved'",[],|r|r.get::<_,String>(0))?, "openai:gpt-5.6-sol");
        Ok(())
    }

    #[test]
    fn current_models_preserve_defaults_and_sync_runtime_capabilities() -> Result<()> {
        let temp = TempDir::new()?;
        let root = temp.path().to_path_buf();
        let paths = AppPaths { database:root.join("database/test.sqlite3"),generated:root.join("generated"),profile:root.join("profile"),
            workspaces:root.join("workspaces"),codex_home:root.join("codex"),backups:root.join("backups"),cache:root.join("cache"),
            logs:root.join("logs"),runtime:root.join("runtime"),data_root:root };
        initialize(&paths)?;
        let conn = Connection::open(&paths.database)?;
        conn.execute("UPDATE task_model_defaults SET model_id='openai:gpt-6-luna' WHERE task_type='maintenance'",[])?;
        conn.execute("UPDATE task_model_defaults SET model_id='openai:gpt-6-astra' WHERE task_type!='maintenance'",[])?;
        let before = crate::db::task_defaults(&paths.database)?;
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM provider_models WHERE model_slug IN ('gpt-6.1-sol','gpt-6-astra','gpt-6-sol','gpt-6-luna','gpt-6.3-astra')",[],|r|r.get::<_,i64>(0))?,5);
        conn.execute("UPDATE provider_models SET enabled=0 WHERE model_slug='gpt-6.1-sol'",[])?;
        drop(conn);
        crate::db::sync_codex_models(&paths.database,&serde_json::json!({"data":[{
            "model":"gpt-6.1-sol","displayName":"GPT-6.1 Sol","inputModalities":["text","image"],
            "supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"max"},{"reasoningEffort":"ultra"}]
        },{"model":"gpt-6-astra","supportedReasoningEfforts":[{"reasoningEffort":"high"}]},
          {"model":"gpt-6-luna","supportedReasoningEfforts":[{"reasoningEffort":"medium"},{"reasoningEffort":"high"}]},
          {"model":"hidden-model","hidden":true}]}))?;
        initialize(&paths)?;
        assert_eq!(serde_json::to_value(before)?,serde_json::to_value(crate::db::task_defaults(&paths.database)?)?);
        let providers = crate::db::providers(&paths.database)?;
        let sol=providers.iter().find(|p|p.id=="openai").unwrap().models.iter().find(|m|m.slug=="gpt-6.1-sol").unwrap();
        assert!(!sol.enabled);
        assert!(sol.supports_vision);
        assert_eq!(sol.reasoning_levels,vec!["low","max","ultra"]);
        let luna=providers.iter().find(|p|p.id=="openai").unwrap().models.iter().find(|m|m.slug=="gpt-6-luna").unwrap();
        assert!(!luna.reasoning_levels.iter().any(|r|r=="ultra"));
        Ok(())
    }

}
