// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

use sqlx::Executor;

#[tokio::test]
async fn upgrade_preserves_group_rights_and_defaults_system_token_management_off() {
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
        pool.execute(sqlx::raw_sql(&migration.sql)).await.unwrap();
    }
    pool.execute(
        "INSERT INTO gateway_groups
            (name, can_manage_agents, can_manage_personal_agents, created_at, updated_at)
         VALUES ('engineering', 1, 1, '2026-01-01', '2026-01-01')",
    )
    .await
    .unwrap();
    let migration = migrations.iter().find(|m| m.version == 99).unwrap();
    pool.execute(sqlx::raw_sql(&migration.sql)).await.unwrap();
    let rights: (bool, bool, bool) = sqlx::query_as(
        "SELECT can_manage_agents, can_manage_personal_agents, can_manage_system_tokens
         FROM gateway_groups WHERE name = 'engineering'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rights, (true, true, false));
    assert!(
        pool.execute("UPDATE gateway_groups SET can_manage_system_tokens = 2")
            .await
            .is_err()
    );
}
