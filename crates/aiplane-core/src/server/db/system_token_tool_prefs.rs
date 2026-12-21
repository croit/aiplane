// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 croit GmbH

//! System bearer capability preferences. Missing keys are On after the token's
//! master switch is enabled.

use std::collections::HashMap;

use sqlx::SqliteExecutor;

use super::{DbError, WriteTx, token_tool_prefs};

const TABLE: &str = "system_token_tool_prefs";
pub const DEFAULT_MODE: i64 = 1;

pub async fn states_for_token<'e>(
    db: impl SqliteExecutor<'e>,
    token_id: &str,
) -> Result<HashMap<String, i64>, DbError> {
    token_tool_prefs::states_for_token_in_table(db, TABLE, token_id).await
}

pub async fn replace_in(
    tx: &mut WriteTx,
    token_id: &str,
    states: &HashMap<String, i64>,
) -> Result<(), DbError> {
    token_tool_prefs::replace_in_table(tx, TABLE, token_id, states).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::db::open;

    #[tokio::test]
    async fn system_preferences_are_isolated_and_cascade_with_the_token() {
        let db = open(std::path::Path::new(":memory:")).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO system_principals (id, name, display, created_by, created_at)
             VALUES ('ci', 'ci', 'CI', 'manager', '2026-01-01');
             INSERT INTO system_tokens (id, principal_id, name, hash, created_by, created_at, expires_at)
             VALUES ('token', 'ci', 'Pipeline', 'hash', 'manager', '2026-01-01', '2027-01-01');",
        )
        .execute(&db)
        .await
        .unwrap();
        let mut tx = WriteTx::begin(&db).await.unwrap();
        let states = HashMap::from([("tool".to_string(), 2)]);
        replace_in(&mut tx, "token", &states).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(states_for_token(&db, "token").await.unwrap(), states);
        assert!(
            token_tool_prefs::states_for_token(&db, "token")
                .await
                .unwrap()
                .is_empty()
        );
        sqlx::query("DELETE FROM system_tokens WHERE id = 'token'")
            .execute(&db)
            .await
            .unwrap();
        assert!(states_for_token(&db, "token").await.unwrap().is_empty());
    }
}
