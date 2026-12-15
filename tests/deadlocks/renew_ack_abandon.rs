// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Orchestration lock renewal against acknowledge and abandon (migration 0026).
//!
//! Acknowledge and abandon change the instance's queue rows and then delete
//! its `instance_locks` row. Before migration 0026, renewal updated
//! `instance_locks` first and the queue rows second, the opposite order, so it
//! could deadlock with either of them (SQLSTATE 40P01). Renewal now updates
//! the queue rows first. Since migration 0026, acknowledge also takes fetch's
//! advisory lock, which renewal takes too, so renewal waits for an
//! acknowledge on that lock before it touches any row. Abandon takes no
//! advisory lock, so against abandon the row order is what prevents the
//! deadlock.
//!
//! The lock-order tests pause acknowledge or abandon after its queue change and start
//! a renewal. Renewal must wait (on the advisory lock for acknowledge, on the
//! queue rows for abandon) without holding the `instance_locks` row, and must
//! fail as released once the other call commits. Both calls send the
//! provider's statement once, on their own connections, so a deadlock shows
//! as SQLSTATE 40P01 instead of being retried away.

use crate::harness::*;
use sqlx::postgres::PgConnection;
use sqlx::Connection;
use std::time::Duration;
use tokio::task::JoinHandle;

/// The call that releases the instance lock while renewal runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Release {
    /// Deletes the queue rows, then the instance lock.
    Acknowledge,
    /// Unlocks the queue rows, then deletes the instance lock.
    Abandon,
}

impl Release {
    fn name(self) -> &'static str {
        match self {
            Release::Acknowledge => "acknowledge",
            Release::Abandon => "abandon",
        }
    }

    /// The trigger event and row condition that match this call's queue
    /// change, and only that change. Renewal's own queue update keeps the
    /// token, so it does not match the abandon condition.
    fn pause_point(self, token: &str) -> (&'static str, String) {
        let token = token_literal(token);
        match self {
            Release::Acknowledge => ("DELETE", format!("OLD.lock_token = {token}")),
            Release::Abandon => (
                "UPDATE",
                format!("OLD.lock_token = {token} AND NEW.lock_token IS NULL"),
            ),
        }
    }

    /// Whether renewal waits for this call on the advisory lock (acknowledge
    /// takes it) or on the queue rows (abandon does not).
    fn renewal_waits_on_advisory_lock(self) -> bool {
        self == Release::Acknowledge
    }

    /// Sends the statement `PostgresProvider` sends for this call once, on its
    /// own connection.
    fn spawn(
        self,
        database_url: String,
        schema: String,
        token: String,
    ) -> JoinHandle<Result<(), sqlx::Error>> {
        tokio::spawn(async move {
            let mut connection = PgConnection::connect(&database_url).await?;
            match self {
                // A turn with no history, no new work and default metadata.
                Release::Acknowledge => {
                    sql_ack(&mut connection, &schema, &token, serde_json::json!([])).await
                }
                Release::Abandon => sqlx::query(&format!(
                    "SELECT {schema}.abandon_orchestration_item($1, $2, NULL, false)"
                ))
                .bind(&token)
                .bind(now_ms())
                .execute(&mut connection)
                .await
                .map(|_| ()),
            }
        })
    }
}

/// Pauses `release` after its queue change, renews while it is paused, and
/// checks that the two do not deadlock and that renewal fails as released.
async fn renew_while_releasing(release: Release) {
    with_schema(move |schema| async move {
        let database_url = database_url();
        let (_provider, instance, token) =
            fetch_new_instance(&schema, Duration::from_secs(60)).await;
        let pool = raw_pool(&database_url).await;
        let name = release.name();

        let ready_key = advisory_key();
        let gate_key = advisory_key();
        let mut gate_connection = PgConnection::connect(&database_url)
            .await
            .expect("failed to connect gate session");
        let mut gate = gate_connection
            .begin()
            .await
            .expect("failed to begin gate transaction");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(gate_key)
            .execute(&mut *gate)
            .await
            .expect("failed to take gate advisory lock");
        let (event, condition) = release.pause_point(&token);
        install_pause_trigger_when(
            &pool,
            &schema,
            "orchestrator_queue",
            event,
            &condition,
            ready_key,
            gate_key,
        )
        .await;

        let releasing = release.spawn(database_url.clone(), schema.clone(), token.clone());
        wait_for_advisory_holder(&pool, ready_key).await;

        let renewal = spawn_sql_renewal(database_url.clone(), schema.clone(), token.clone(), 60);
        wait_for_call_to_wait(
            &pool,
            &schema,
            "renew_orchestration_item_lock",
            release.renewal_waits_on_advisory_lock(),
        )
        .await;
        // The paused call has not reached instance_locks yet, so only renewal
        // can hold that row now.
        let renewal_held_instance_row = instance_lock_row_is_held(&pool, &schema, &instance).await;

        timed("gate release", gate.commit())
            .await
            .expect("failed to release the paused call");
        let release_result = timed(name, releasing)
            .await
            .unwrap_or_else(|_| panic!("{name} task panicked"));
        let renewal_result = timed("renewal", renewal)
            .await
            .expect("renewal task panicked");

        assert_not_deadlock_victim(name, &release_result);
        assert_not_deadlock_victim("renewal", &renewal_result);
        release_result.unwrap_or_else(|error| panic!("{name} must succeed: {error}"));
        assert!(
            !renewal_held_instance_row,
            "renewal held the instance_locks row while it waited for the queue rows; \
             {name} deletes that row next, so the two can deadlock"
        );
        assert_lease_gone(renewal_result);

        assert!(
            read_lease(&pool, &schema, &instance).await.is_none(),
            "renewal must not recreate a released lock"
        );
        let queue = read_queue(&pool, &schema, &instance).await;
        match release {
            Release::Acknowledge => assert!(
                queue.is_empty(),
                "acknowledged messages must stay deleted: {queue:?}"
            ),
            Release::Abandon => {
                assert!(!queue.is_empty(), "abandoned messages must stay queued");
                assert!(
                    queue.iter().all(|row| *row == (None, None)),
                    "renewal must not lock abandoned messages again: {queue:?}"
                );
            }
        }
    })
    .await;
}

/// Acknowledge pauses after it deletes the instance's queue rows and before it
/// deletes the instance lock. Renewal must wait for acknowledge's advisory
/// lock without holding the instance lock; once acknowledge commits, renewal
/// must fail because the lock was released. Opposite row orders deadlock here
/// when neither takes the advisory lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renewal_and_acknowledge_lock_rows_in_the_same_order() {
    renew_while_releasing(Release::Acknowledge).await;
}

/// Abandon pauses after it unlocks the instance's queue rows and before it
/// deletes the instance lock. Renewal must wait for the queue rows without
/// holding the instance lock; once abandon commits, renewal must fail because
/// the lock was released, and the messages must stay unlocked. Opposite row
/// orders deadlock here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renewal_and_abandon_lock_rows_in_the_same_order() {
    renew_while_releasing(Release::Abandon).await;
}

/// A rolled-back abandon leaves the token in place. A SHARE lock can also
/// block the write even after SELECT FOR UPDATE has locked both sets of rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renewal_cannot_revive_a_lease_after_a_late_wait() {
    use duroxide_pg::{PostgresProvider, ProviderConfig};

    enum Blocker {
        Abandon,
        InstanceRow,
        QueueWrite,
    }

    for notifications in [false, true] {
        for blocker in [Blocker::Abandon, Blocker::InstanceRow, Blocker::QueueWrite] {
            with_schema(move |schema| async move {
                let url = database_url();
                if notifications {
                    let mut config = ProviderConfig::url(&url);
                    config.schema_name = Some(schema.clone());
                    config.long_poll.enabled = true;
                    PostgresProvider::new_with_config(config)
                        .await
                        .expect("activate triggers");
                }
                let pool = raw_pool(&url).await;
                let (_provider, instance, token) =
                    fetch_new_instance(&schema, Duration::from_secs(4)).await;
                let before = read_lease(&pool, &schema, &instance).await.unwrap();
                let mut gate = pool.begin().await.unwrap();
                match blocker {
                    Blocker::Abandon => {
                        sqlx::query(&format!(
                            "SELECT {schema}.abandon_orchestration_item($1, $2, NULL, false)"
                        ))
                        .bind(&token)
                        .bind(now_ms())
                        .execute(&mut *gate)
                        .await
                        .unwrap();
                    }
                    Blocker::InstanceRow => {
                        sqlx::query(&format!(
                            "SELECT 1 FROM {schema}.instance_locks WHERE lock_token = $1 FOR UPDATE"
                        ))
                        .bind(&token)
                        .fetch_one(&mut *gate)
                        .await
                        .unwrap();
                    }
                    Blocker::QueueWrite => {
                        sqlx::query(&format!(
                            "LOCK TABLE {schema}.orchestrator_queue IN SHARE MODE"
                        ))
                        .execute(&mut *gate)
                        .await
                        .unwrap();
                    }
                }
                let renewal = spawn_sql_renewal(url, schema.clone(), token.clone(), 60);
                wait_for_call_to_wait(&pool, &schema, "renew_orchestration_item_lock", false).await;
                assert!(database_now_ms(&pool).await < before.locked_until);
                timed(
                    "lease expiry",
                    sleep_until_database_time(&pool, before.locked_until),
                )
                .await;
                timed("unblock renewal", gate.rollback()).await.unwrap();
                let result = timed("renewal", renewal).await.unwrap();
                assert_not_deadlock_victim("renewal", &result);
                assert_lease_gone(result);
                let after = read_lease(&pool, &schema, &instance).await.unwrap();
                assert_eq!(after.token, token);
                assert_eq!(after.locked_until, before.locked_until);
                assert_eq!(after.queue, before.queue);
            })
            .await;
        }
    }
}
