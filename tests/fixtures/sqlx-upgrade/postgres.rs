use crate::workload::{self, Arguments, Mode, Role};
use anyhow::{Context, Result, ensure};
use duroxide_pg::{MigrationPolicy, PostgresProvider, ProviderConfig};
use serde_json::Value;
use sqlx::{Connection, PgConnection};
use std::sync::Arc;

async fn snapshot(url: &str, schema: &str) -> Result<Value> {
    let mut connection = PgConnection::connect(url).await?;
    sqlx::query("SELECT set_config('search_path', $1, false)")
        .bind(format!("{schema},pg_temp"))
        .execute(&mut connection)
        .await?;
    // This workload writes one key once; terminal acknowledgement moves it from delta to base.
    let state: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'ledger', (SELECT jsonb_agg(to_jsonb(m) ORDER BY version) FROM _duroxide_migrations m),
            'functions', (SELECT jsonb_agg(pg_get_functiondef(p.oid) ORDER BY p.oid)
                          FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                          WHERE n.nspname = $1),
            'kv', (SELECT jsonb_agg(to_jsonb(k) ORDER BY instance_id, key) FROM (
                SELECT instance_id, key, value, last_updated_at_ms FROM kv_store
                UNION ALL
                SELECT instance_id, key, value, last_updated_at_ms FROM kv_delta
            ) k))",
    )
    .bind(schema)
    .fetch_one(&mut connection)
    .await?;
    connection.close().await?;
    ensure!(
        state["ledger"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "missing migration ledger"
    );
    ensure!(
        state["functions"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "missing stored functions"
    );
    ensure!(
        state["kv"].as_array().is_some_and(|rows| rows.len() == 1),
        "expected the fixture's single durable KV entry"
    );
    Ok(state)
}

pub async fn run(role: Role) -> Result<()> {
    let args = Arguments::parse(role)?;
    ensure!(
        args.store.starts_with("sqlx_upgrade_")
            && args.store.len() <= 63
            && args
                .store
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
        "use a unique sqlx_upgrade_ schema containing only lowercase ASCII letters, digits and underscores"
    );
    let url = std::env::var("DATABASE_URL")
        .context("DATABASE_URL must explicitly name an owned test database")?;
    let mut connection = PgConnection::connect(&url).await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname = $1)")
            .bind(&args.store)
            .fetch_one(&mut connection)
            .await?;
    connection.close().await?;
    ensure!(
        exists != (args.mode == Mode::Seed),
        "seed requires a fresh schema; other phases require the legacy schema"
    );

    let before = if args.mode == Mode::Seed {
        None
    } else {
        let before = snapshot(&url, &args.store).await?;
        let legacy: Value = args.read("legacy-catalog.json")?;
        ensure!(
            before == legacy,
            "legacy migration rows, function definitions or KV metadata changed"
        );
        Some(before)
    };
    let mut config = ProviderConfig::url(&url);
    config.schema_name = Some(args.store.clone());
    config.migration_policy = if matches!(args.mode, Mode::Seed | Mode::Resume) {
        MigrationPolicy::ApplyAll
    } else {
        MigrationPolicy::VerifyOnly
    };
    let provider = Arc::new(PostgresProvider::new_with_config(config).await?);
    if let Some(before) = &before {
        ensure!(
            snapshot(&url, &args.store).await? == *before,
            "provider startup mutated existing schema or KV state"
        );
    }
    let result = workload::run(&args, provider.clone()).await;
    let after = snapshot(&url, &args.store).await;
    provider.pool().close().await;
    result?;
    let after = after?;
    if let Some(before) = &before {
        ensure!(
            after == *before,
            "recovery changed migration rows, definitions or prior KV metadata"
        );
    } else {
        args.write("legacy-catalog.json", &after)?;
    }
    args.write(
        &format!("{}-catalog.json", args.mode.name()),
        &serde_json::json!({"before": before, "after": after}),
    )?;
    Ok(())
}
