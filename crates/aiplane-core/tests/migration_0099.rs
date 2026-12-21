// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

use std::path::Path;

use aiplane_core::server::db::open;
use sqlx::Executor;

#[tokio::test]
async fn upgrade_preserves_group_rights_and_defaults_system_token_tools_on() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .in_memory(true)
                .foreign_keys(false),
        )
        .await
        .unwrap();
    let migrations = sqlx::migrate!("./migrations");
    for migration in migrations.iter().filter(|migration| migration.version < 99) {
        pool.execute(sqlx::raw_sql(migration.sql.clone()))
            .await
            .unwrap();
    }
    pool.execute(
        "INSERT INTO gateway_groups
            (name, can_manage_agents, can_manage_personal_agents, created_at, updated_at)
         VALUES ('engineering', 1, 1, '2026-01-01', '2026-01-01')",
    )
    .await
    .unwrap();
    pool.execute(
        "INSERT INTO system_principals (id, name, display, created_by, created_at)
         VALUES ('ci', 'ci', 'CI', 'manager', '2026-01-01');
         INSERT INTO system_tokens (id, principal_id, name, hash, created_by, created_at, expires_at)
         VALUES ('token', 'ci', 'Pipeline', 'hash', 'manager', '2026-01-01', '2027-01-01')",
    )
    .await
    .unwrap();
    let migration = migrations.iter().find(|m| m.version == 99).unwrap();
    pool.execute(sqlx::raw_sql(migration.sql.clone()))
        .await
        .unwrap();
    let rights: (bool, bool, bool) = sqlx::query_as(
        "SELECT can_manage_agents, can_manage_personal_agents, can_manage_system_tokens
         FROM gateway_groups WHERE name = 'engineering'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rights, (true, true, false));
    let priority: Option<String> = sqlx::query_scalar("SELECT priority FROM system_tokens")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(priority, None);
    let enabled: bool = sqlx::query_scalar("SELECT tools_enabled FROM system_tokens")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        enabled,
        "existing system tokens already offer their granted tools"
    );
    pool.execute(
        "INSERT INTO system_tokens (id, principal_id, name, hash, created_by, created_at, expires_at)
         VALUES ('new-token', 'ci', 'Pipeline', 'new-hash', 'manager', '2026-01-01', '2027-01-01')",
    )
    .await
    .unwrap();
    let enabled: bool =
        sqlx::query_scalar("SELECT tools_enabled FROM system_tokens WHERE id = 'new-token'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let personal_default: String = sqlx::query_scalar(
        "SELECT dflt_value FROM pragma_table_info('tokens') WHERE name = 'tools_enabled'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(personal_default, "0");
    assert!(
        enabled,
        "new system tokens offer their granted tools by default"
    );
    assert!(
        pool.execute("UPDATE system_tokens SET priority = 'urgent'")
            .await
            .is_err()
    );
    assert!(
        pool.execute("UPDATE gateway_groups SET can_manage_system_tokens = 2")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn system_token_schema_matches_its_fixture() {
    let pool = open(Path::new(":memory:")).await.unwrap();
    let statements: Vec<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_schema
         WHERE type = 'table' AND name IN ('system_tokens', 'system_token_tool_prefs')
         ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let actual = statements
        .iter()
        .map(|sql| sql.split_whitespace().collect::<Vec<_>>().join(" ") + "\n")
        .collect::<String>();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/schema_after_system_tokens.txt");
    if std::env::var_os("UPDATE_SCHEMA_FIXTURE").is_some() {
        std::fs::write(fixture, actual).unwrap();
    } else {
        assert_eq!(actual, std::fs::read_to_string(fixture).unwrap());
    }
}
