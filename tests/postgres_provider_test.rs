// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::sync::{Arc, Once};

use duroxide::provider_validation::{
    atomicity, bulk_deletion, cancellation, capability_filtering, custom_status, deletion,
    error_handling, instance_creation, instance_locking, kv_store, lock_expiration, management,
    multi_execution, prune, queue_semantics, sessions, tag_filtering,
};
use duroxide::provider_validations::{race_replay, ProviderFactory};
use duroxide::providers::Provider;
use duroxide_pg::{PostgresProvider, ProviderConfig};
use sqlx::postgres::PgPoolOptions;
use tracing_subscriber::EnvFilter;

static INIT_LOGGING: Once = Once::new();

fn init_test_logging() {
    INIT_LOGGING.call_once(|| {
        let env_filter =
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("debug"));

        // Try to initialize, but ignore if already initialized (e.g., by duroxide runtime)
        let _ = tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_max_level(tracing::Level::DEBUG)
            .with_test_writer()
            .try_init();
    });
}

fn get_database_url() -> String {
    dotenvy::dotenv().ok();
    std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for provider validation tests")
}

fn next_schema_name() -> String {
    let guid = uuid::Uuid::new_v4().to_string();
    let suffix = &guid[guid.len() - 8..]; // Last 8 characters
    format!("validation_test_{suffix}")
}

async fn reset_schema(database_url: &str, schema_name: &str) {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(database_url)
        .await
        .expect("Failed to connect to database for schema reset");

    if schema_name == "public" {
        let tables = [
            "sessions",
            "instances",
            "executions",
            "history",
            "orchestrator_queue",
            "worker_queue",
            "instance_locks",
        ];

        for table in tables {
            let qualified = format!("public.{table}");
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP TABLE IF EXISTS {qualified} CASCADE"
            )))
            .execute(&pool)
            .await
            .expect("Failed to drop table in public schema");
        }
    } else {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {schema_name} CASCADE"
        )))
        .execute(&pool)
        .await
        .expect("Failed to drop validation schema");
    }
}

pub struct PostgresProviderFactory {
    database_url: String,
    lock_timeout_ms: u64,
    schema_names: std::sync::Mutex<Vec<String>>,
    long_poll: bool,
}

impl Default for PostgresProviderFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl PostgresProviderFactory {
    pub fn new() -> Self {
        init_test_logging();
        let long_poll = std::env::var_os("DUROXIDE_PG_TEST_LONG_POLL")
            .map(|value| {
                value
                    .to_str()
                    .and_then(|value| value.parse::<bool>().ok())
                    .expect("DUROXIDE_PG_TEST_LONG_POLL must be true or false")
            })
            .unwrap_or(false);
        Self {
            database_url: get_database_url(),
            lock_timeout_ms: 30_000, // 30 seconds - must match hardcoded timeout in validation tests
            schema_names: std::sync::Mutex::new(Vec::new()),
            long_poll,
        }
    }

    async fn create_postgres_provider(&self) -> Arc<PostgresProvider> {
        let schema_name = next_schema_name();
        reset_schema(&self.database_url, &schema_name).await;

        // A validation can create multiple providers (e.g. session and non-session cases).
        self.schema_names.lock().unwrap().push(schema_name.clone());

        let mut config = ProviderConfig::url(&self.database_url);
        config.schema_name = Some(schema_name);
        config.long_poll.enabled = self.long_poll;
        let provider = PostgresProvider::new_with_config(config)
            .await
            .expect("Failed to create Postgres provider for validation tests");

        Arc::new(provider)
    }

    fn current_schema_name(&self) -> String {
        self.schema_names
            .lock()
            .unwrap()
            .last()
            .expect("validation provider not created")
            .clone()
    }

    async fn cleanup_schemas(&self) {
        let schema_names = std::mem::take(&mut *self.schema_names.lock().unwrap());
        for schema_name in schema_names {
            reset_schema(&self.database_url, &schema_name).await;
        }
    }
}

#[async_trait::async_trait]
impl ProviderFactory for PostgresProviderFactory {
    async fn create_provider(&self) -> Arc<dyn Provider> {
        self.create_postgres_provider().await as Arc<dyn Provider>
    }

    fn lock_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.lock_timeout_ms)
    }

    fn short_poll_threshold(&self) -> std::time::Duration {
        std::time::Duration::from_millis(500)
    }

    async fn corrupt_instance_history(&self, instance: &str) {
        let schema = self.current_schema_name();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&self.database_url)
            .await
            .expect("Failed to connect for corruption");

        let query = format!(
            "UPDATE {schema}.history SET event_data = '{{\"garbage\": true}}' WHERE instance_id = $1"
        );
        sqlx::query(sqlx::AssertSqlSafe(query))
            .bind(instance)
            .execute(&pool)
            .await
            .expect("Failed to corrupt history");
    }

    async fn get_max_attempt_count(&self, instance: &str) -> u32 {
        let schema = self.current_schema_name();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&self.database_url)
            .await
            .expect("Failed to connect for attempt count");

        let query = format!(
            "SELECT COALESCE(MAX(attempt_count), 0) FROM {schema}.orchestrator_queue WHERE instance_id = $1"
        );
        let count: (i32,) = sqlx::query_as(sqlx::AssertSqlSafe(query))
            .bind(instance)
            .fetch_one(&pool)
            .await
            .expect("Failed to get attempt count");
        count.0 as u32
    }
}

macro_rules! provider_validation_test {
    ($module:ident :: $test_fn:ident) => {
        #[tokio::test]
        async fn $test_fn() {
            let factory = PostgresProviderFactory::new();
            $module::$test_fn(&factory).await;
            factory.cleanup_schemas().await;
        }
    };
}

mod race_replay_tests {
    use super::*;

    provider_validation_test!(race_replay::test_duplicate_start_preserves_pinned_handler);
    provider_validation_test!(race_replay::test_continue_as_new_unregistered_backoff);
    provider_validation_test!(race_replay::test_continue_as_new_duplicate_start);
    provider_validation_test!(
        race_replay::test_continue_as_new_poisoned_successor_is_own_execution
    );
    provider_validation_test!(race_replay::test_queue_race_cancellation_replay);
    provider_validation_test!(race_replay::test_continue_as_new_queue_race_replay);
    provider_validation_test!(race_replay::test_queue_replay_version_stamp_roundtrip);
    provider_validation_test!(race_replay::test_positional_wait_race_replay);
    provider_validation_test!(race_replay::test_legacy_queue_race_decision_preserved);

    #[tokio::test]
    async fn test_continue_as_new_transition_delivery_legacy_stamp() {
        let factory = PostgresProviderFactory::new();
        race_replay::test_continue_as_new_transition_delivery(&factory, "0.1.30").await;
        factory.cleanup_schemas().await;
    }

    #[tokio::test]
    async fn test_continue_as_new_transition_delivery_new_stamp() {
        let factory = PostgresProviderFactory::new();
        race_replay::test_continue_as_new_transition_delivery(&factory, "0.1.31").await;
        factory.cleanup_schemas().await;
    }
}

mod atomicity_tests {
    use super::*;

    provider_validation_test!(atomicity::test_atomicity_failure_rollback);
    provider_validation_test!(atomicity::test_multi_operation_atomic_ack);
    provider_validation_test!(atomicity::test_lock_released_only_on_successful_ack);
    provider_validation_test!(atomicity::test_concurrent_ack_prevention);
    provider_validation_test!(atomicity::test_ack_work_item_duplicate_rejected);
}

mod error_handling_tests {
    use super::*;

    provider_validation_test!(error_handling::test_invalid_lock_token_on_ack);
    provider_validation_test!(error_handling::test_duplicate_event_id_rejection);
    provider_validation_test!(error_handling::test_missing_instance_metadata);
    provider_validation_test!(error_handling::test_corrupted_serialization_data);
    provider_validation_test!(error_handling::test_lock_expiration_during_ack);
    provider_validation_test!(error_handling::test_read_corrupted_history_returns_error);
    provider_validation_test!(
        error_handling::test_read_with_execution_corrupted_history_returns_error
    );
}

mod instance_creation_tests {
    use super::*;
    provider_validation_test!(instance_creation::test_instance_creation_via_metadata);
    provider_validation_test!(instance_creation::test_no_instance_creation_on_enqueue);
    provider_validation_test!(instance_creation::test_null_version_handling);
    provider_validation_test!(instance_creation::test_sub_orchestration_instance_creation);
}

mod instance_locking_tests {
    use super::*;

    provider_validation_test!(instance_locking::test_exclusive_instance_lock);
    provider_validation_test!(instance_locking::test_lock_token_uniqueness);
    provider_validation_test!(instance_locking::test_invalid_lock_token_rejection);
    provider_validation_test!(instance_locking::test_concurrent_instance_fetching);
    provider_validation_test!(instance_locking::test_completions_arriving_during_lock_blocked);
    provider_validation_test!(instance_locking::test_cross_instance_lock_isolation);
    provider_validation_test!(instance_locking::test_message_tagging_during_lock);
    provider_validation_test!(instance_locking::test_ack_only_affects_locked_messages);
    provider_validation_test!(instance_locking::test_multi_threaded_lock_contention);
    provider_validation_test!(instance_locking::test_multi_threaded_no_duplicate_processing);
    provider_validation_test!(instance_locking::test_multi_threaded_lock_expiration_recovery);
}

mod lock_expiration_tests {
    use super::*;

    provider_validation_test!(lock_expiration::test_lock_expires_after_timeout);
    provider_validation_test!(lock_expiration::test_abandon_releases_lock_immediately);
    provider_validation_test!(lock_expiration::test_abandon_work_item_releases_lock);
    provider_validation_test!(lock_expiration::test_abandon_work_item_with_delay);
    provider_validation_test!(lock_expiration::test_lock_renewal_on_ack);
    provider_validation_test!(lock_expiration::test_concurrent_lock_attempts_respect_expiration);
    provider_validation_test!(lock_expiration::test_worker_lock_renewal_success);
    provider_validation_test!(lock_expiration::test_worker_lock_renewal_invalid_token);
    provider_validation_test!(lock_expiration::test_worker_lock_renewal_after_expiration);
    provider_validation_test!(lock_expiration::test_worker_lock_renewal_extends_timeout);
    provider_validation_test!(lock_expiration::test_worker_lock_renewal_after_ack);
    provider_validation_test!(lock_expiration::test_orchestration_lock_renewal_after_expiration);
    provider_validation_test!(lock_expiration::test_worker_ack_fails_after_lock_expiry);
}

mod multi_execution_tests {
    use super::*;

    provider_validation_test!(multi_execution::test_execution_isolation);
    provider_validation_test!(multi_execution::test_latest_execution_detection);
    provider_validation_test!(multi_execution::test_execution_id_sequencing);
    provider_validation_test!(multi_execution::test_continue_as_new_creates_new_execution);
    provider_validation_test!(multi_execution::test_execution_history_persistence);
}

mod queue_semantics_tests {
    use super::*;

    provider_validation_test!(queue_semantics::test_worker_queue_fifo_ordering);
    provider_validation_test!(
        queue_semantics::test_worker_deferred_item_does_not_starve_ready_work
    );
    provider_validation_test!(queue_semantics::test_worker_peek_lock_semantics);
    provider_validation_test!(queue_semantics::test_worker_ack_atomicity);
    provider_validation_test!(queue_semantics::test_timer_delayed_visibility);
    provider_validation_test!(queue_semantics::test_lost_lock_token_handling);
    provider_validation_test!(queue_semantics::test_worker_item_immediate_visibility);
    provider_validation_test!(queue_semantics::test_worker_delayed_visibility_skips_future_items);
    provider_validation_test!(queue_semantics::test_orphan_queue_messages_dropped);
}

mod management_tests {
    use super::*;

    provider_validation_test!(management::test_list_instances);
    provider_validation_test!(management::test_list_instances_by_status);
    provider_validation_test!(management::test_list_executions);
    provider_validation_test!(management::test_get_instance_info);
    provider_validation_test!(management::test_get_execution_info);
    provider_validation_test!(management::test_get_instance_stats_nonexistent);
    provider_validation_test!(management::test_get_instance_stats_history);
    provider_validation_test!(management::test_get_instance_stats_kv);
    provider_validation_test!(management::test_get_instance_stats_carry_forward);
    provider_validation_test!(management::test_get_instance_stats_kv_delta_only);
    provider_validation_test!(management::test_get_instance_stats_kv_merged);
    provider_validation_test!(management::test_get_system_metrics);
    provider_validation_test!(management::test_get_queue_depths);
}

mod poison_message_tests {
    use super::*;
    use duroxide::provider_validation::poison_message;

    provider_validation_test!(poison_message::orchestration_attempt_count_starts_at_one);
    provider_validation_test!(poison_message::orchestration_attempt_count_increments_on_refetch);
    provider_validation_test!(poison_message::worker_attempt_count_starts_at_one);
    provider_validation_test!(poison_message::worker_attempt_count_increments_on_lock_expiry);
    provider_validation_test!(poison_message::attempt_count_is_per_message);
    provider_validation_test!(poison_message::abandon_work_item_ignore_attempt_decrements);
    provider_validation_test!(poison_message::abandon_orchestration_item_ignore_attempt_decrements);
    provider_validation_test!(poison_message::orchestration_ignore_attempt_preserves_hidden_start);
    provider_validation_test!(
        poison_message::orchestration_delayed_abandon_preserves_unlocked_rows
    );
    provider_validation_test!(poison_message::ignore_attempt_never_goes_negative);
    provider_validation_test!(poison_message::max_attempt_count_across_message_batch);
}

mod long_polling_tests {
    use super::*;
    use duroxide::provider_validation::long_polling;

    #[tokio::test]
    async fn test_short_poll_returns_immediately() {
        let factory = PostgresProviderFactory {
            long_poll: false,
            ..PostgresProviderFactory::new()
        };
        let provider = factory.create_provider().await;
        long_polling::test_short_poll_returns_immediately(
            &*provider,
            factory.short_poll_threshold(),
        )
        .await;
        factory.cleanup_schemas().await;
    }

    #[tokio::test]
    async fn test_short_poll_work_item_returns_immediately() {
        let factory = PostgresProviderFactory {
            long_poll: false,
            ..PostgresProviderFactory::new()
        };
        let provider = factory.create_provider().await;
        long_polling::test_short_poll_work_item_returns_immediately(
            &*provider,
            factory.short_poll_threshold(),
        )
        .await;
        factory.cleanup_schemas().await;
    }

    #[tokio::test]
    async fn test_fetch_respects_timeout_upper_bound() {
        let factory = PostgresProviderFactory::new();
        let provider = factory.create_provider().await;
        long_polling::test_fetch_respects_timeout_upper_bound(&*provider).await;
        factory.cleanup_schemas().await;
    }
}

mod cancellation_tests {
    use super::*;

    provider_validation_test!(
        cancellation::test_fetch_returns_running_state_for_active_orchestration
    );
    provider_validation_test!(
        cancellation::test_fetch_returns_terminal_state_when_orchestration_completed
    );
    provider_validation_test!(
        cancellation::test_fetch_returns_terminal_state_when_orchestration_failed
    );
    provider_validation_test!(
        cancellation::test_fetch_returns_terminal_state_when_orchestration_continued_as_new
    );
    provider_validation_test!(cancellation::test_fetch_returns_missing_state_when_instance_deleted);
    provider_validation_test!(cancellation::test_renew_returns_running_when_orchestration_active);
    provider_validation_test!(
        cancellation::test_renew_returns_terminal_when_orchestration_completed
    );
    provider_validation_test!(cancellation::test_renew_returns_missing_when_instance_deleted);
    provider_validation_test!(cancellation::test_ack_work_item_none_deletes_without_enqueue);
    // Lock-stealing tests
    provider_validation_test!(cancellation::test_cancelled_activities_deleted_from_worker_queue);
    provider_validation_test!(cancellation::test_ack_work_item_fails_when_entry_deleted);
    provider_validation_test!(cancellation::test_renew_fails_when_entry_deleted);
    provider_validation_test!(cancellation::test_cancelling_nonexistent_activities_is_idempotent);
    provider_validation_test!(cancellation::test_batch_cancellation_deletes_multiple_activities);
    provider_validation_test!(
        cancellation::test_same_activity_in_worker_items_and_cancelled_is_noop
    );
    provider_validation_test!(cancellation::test_orphan_activity_after_instance_force_deletion);
}

mod deletion_tests {
    use super::*;

    provider_validation_test!(deletion::test_delete_terminal_instances);
    provider_validation_test!(deletion::test_delete_running_rejected_force_succeeds);
    provider_validation_test!(deletion::test_delete_nonexistent_instance);
    provider_validation_test!(deletion::test_delete_cleans_queues_and_locks);
    provider_validation_test!(deletion::test_cascade_delete_hierarchy);
    provider_validation_test!(deletion::test_list_children);
    provider_validation_test!(deletion::test_delete_get_parent_id);
    provider_validation_test!(deletion::test_delete_get_instance_tree);
    provider_validation_test!(deletion::test_delete_instances_atomic);
    provider_validation_test!(deletion::test_delete_instances_atomic_force);
    provider_validation_test!(deletion::test_delete_instances_atomic_orphan_detection);
    provider_validation_test!(deletion::test_force_delete_prevents_ack_recreation);
    provider_validation_test!(deletion::test_stale_activity_after_delete_recreate);
}

mod prune_tests {
    use super::*;

    provider_validation_test!(prune::test_prune_options_combinations);
    provider_validation_test!(prune::test_prune_safety);
    provider_validation_test!(prune::test_prune_bulk);
    provider_validation_test!(prune::test_prune_bulk_includes_running_instances);
}

mod bulk_deletion_tests {
    use super::*;

    provider_validation_test!(bulk_deletion::test_delete_instance_bulk_filter_combinations);
    provider_validation_test!(bulk_deletion::test_delete_instance_bulk_safety_and_limits);
    provider_validation_test!(bulk_deletion::test_delete_instance_bulk_completed_before_filter);
    provider_validation_test!(bulk_deletion::test_delete_instance_bulk_cascades_to_children);
}

mod capability_filtering_tests {
    use super::*;

    provider_validation_test!(capability_filtering::test_fetch_with_filter_none_returns_any_item);
    provider_validation_test!(capability_filtering::test_fetch_with_compatible_filter_returns_item);
    provider_validation_test!(capability_filtering::test_fetch_with_incompatible_filter_skips_item);
    provider_validation_test!(
        capability_filtering::test_fetch_filter_skips_incompatible_selects_compatible
    );
    provider_validation_test!(
        capability_filtering::test_fetch_filter_does_not_lock_skipped_instances
    );
    provider_validation_test!(
        capability_filtering::test_fetch_filter_null_pinned_version_always_compatible
    );
    provider_validation_test!(capability_filtering::test_fetch_filter_boundary_versions);
    provider_validation_test!(capability_filtering::test_pinned_version_stored_via_ack_metadata);
    provider_validation_test!(
        capability_filtering::test_pinned_version_immutable_across_ack_cycles
    );
    provider_validation_test!(
        capability_filtering::test_continue_as_new_execution_gets_own_pinned_version
    );
    provider_validation_test!(
        capability_filtering::test_filter_with_empty_supported_versions_returns_nothing
    );
    provider_validation_test!(capability_filtering::test_concurrent_filtered_fetch_no_double_lock);
    provider_validation_test!(
        capability_filtering::test_ack_stores_pinned_version_via_metadata_update
    );
    provider_validation_test!(capability_filtering::test_provider_updates_pinned_version_when_told);
    provider_validation_test!(
        capability_filtering::test_fetch_corrupted_history_filtered_vs_unfiltered
    );
    provider_validation_test!(
        capability_filtering::test_fetch_deserialization_error_increments_attempt_count
    );
    provider_validation_test!(
        capability_filtering::test_fetch_deserialization_error_eventually_reaches_poison
    );
    provider_validation_test!(
        capability_filtering::test_fetch_filter_applied_before_history_deserialization
    );
    provider_validation_test!(capability_filtering::test_fetch_single_range_only_uses_first_range);
    provider_validation_test!(capability_filtering::test_ack_appends_event_to_corrupted_history);
}

mod session_tests {
    use super::*;

    provider_validation_test!(sessions::test_non_session_items_fetchable_by_any_worker);
    provider_validation_test!(sessions::test_session_item_claimable_when_no_session);
    provider_validation_test!(sessions::test_session_affinity_same_worker);
    provider_validation_test!(sessions::test_session_affinity_blocks_other_worker);
    provider_validation_test!(sessions::test_different_sessions_different_workers);
    provider_validation_test!(sessions::test_mixed_session_and_non_session_items);
    provider_validation_test!(sessions::test_session_claimable_after_lock_expiry);
    provider_validation_test!(sessions::test_none_session_skips_session_items);
    provider_validation_test!(sessions::test_some_session_returns_all_items);
    provider_validation_test!(sessions::test_session_lock_expires_new_owner_gets_redelivery);
    provider_validation_test!(sessions::test_session_lock_expires_same_worker_reacquires);
    provider_validation_test!(sessions::test_renew_session_lock_active);
    provider_validation_test!(sessions::test_renew_session_lock_skips_idle);
    provider_validation_test!(sessions::test_renew_session_lock_no_sessions);
    provider_validation_test!(sessions::test_cleanup_removes_expired_no_items);
    provider_validation_test!(sessions::test_cleanup_keeps_sessions_with_pending_items);
    provider_validation_test!(sessions::test_cleanup_keeps_active_sessions);
    provider_validation_test!(sessions::test_ack_updates_session_last_activity);
    provider_validation_test!(sessions::test_renew_work_item_updates_session_last_activity);
    provider_validation_test!(sessions::test_session_items_processed_in_order);
    provider_validation_test!(sessions::test_non_session_items_returned_with_session_config);
    provider_validation_test!(sessions::test_shared_worker_id_any_caller_can_fetch_owned_session);
    provider_validation_test!(sessions::test_concurrent_session_claim_only_one_wins);
    provider_validation_test!(sessions::test_session_takeover_after_lock_expiry);
    provider_validation_test!(sessions::test_cleanup_then_new_item_recreates_session);
    provider_validation_test!(sessions::test_abandoned_session_item_retryable);
    provider_validation_test!(sessions::test_abandoned_session_item_ignore_attempt);
    provider_validation_test!(sessions::test_renew_session_lock_after_expiry_returns_zero);
    provider_validation_test!(sessions::test_original_worker_reclaims_expired_session);
    provider_validation_test!(
        sessions::test_activity_lock_expires_session_lock_valid_same_worker_refetches
    );
    provider_validation_test!(sessions::test_both_locks_expire_different_worker_claims);
    provider_validation_test!(sessions::test_session_lock_expires_activity_lock_valid_ack_succeeds);
    provider_validation_test!(sessions::test_session_lock_renewal_extends_past_original_timeout);
}

mod custom_status_tests {
    use super::*;

    provider_validation_test!(custom_status::test_custom_status_set);
    provider_validation_test!(custom_status::test_custom_status_clear);
    provider_validation_test!(custom_status::test_custom_status_none_preserves);
    provider_validation_test!(custom_status::test_custom_status_version_increments);
    provider_validation_test!(custom_status::test_custom_status_polling_no_change);
    provider_validation_test!(custom_status::test_custom_status_nonexistent_instance);
    provider_validation_test!(custom_status::test_custom_status_default_on_new_instance);
}

mod tag_filtering_tests {
    use super::*;

    provider_validation_test!(tag_filtering::test_default_only_fetches_untagged);
    provider_validation_test!(tag_filtering::test_tags_fetches_only_matching);
    provider_validation_test!(tag_filtering::test_default_and_fetches_untagged_and_matching);
    provider_validation_test!(tag_filtering::test_none_filter_returns_nothing);
    provider_validation_test!(tag_filtering::test_multi_tag_filter);
    provider_validation_test!(tag_filtering::test_tag_round_trip_preservation);
    provider_validation_test!(tag_filtering::test_any_filter_fetches_everything);
    provider_validation_test!(tag_filtering::test_tag_survives_abandon_and_refetch);
    provider_validation_test!(tag_filtering::test_multi_runtime_tag_isolation);
    provider_validation_test!(tag_filtering::test_tag_preserved_through_ack_orchestration_item);
}

mod kv_store_tests {
    use super::*;

    provider_validation_test!(kv_store::test_kv_set_and_get);
    provider_validation_test!(kv_store::test_kv_overwrite);
    provider_validation_test!(kv_store::test_kv_clear_single);
    provider_validation_test!(kv_store::test_kv_clear_all);
    provider_validation_test!(kv_store::test_kv_get_nonexistent);
    provider_validation_test!(kv_store::test_kv_snapshot_in_fetch);
    provider_validation_test!(kv_store::test_kv_snapshot_after_clear_single);
    provider_validation_test!(kv_store::test_kv_snapshot_after_clear_all);
    provider_validation_test!(kv_store::test_kv_execution_id_tracking);
    provider_validation_test!(kv_store::test_kv_cross_execution_overwrite);
    provider_validation_test!(kv_store::test_kv_cross_execution_remove_readd);
    provider_validation_test!(kv_store::test_kv_prune_preserves_overwritten);
    provider_validation_test!(kv_store::test_kv_prune_preserves_all_keys);
    provider_validation_test!(kv_store::test_kv_instance_isolation);
    provider_validation_test!(kv_store::test_kv_delete_instance_cascades);
    provider_validation_test!(kv_store::test_kv_clear_nonexistent_key);
    provider_validation_test!(kv_store::test_kv_get_unknown_instance);
    provider_validation_test!(kv_store::test_kv_set_after_clear);
    provider_validation_test!(kv_store::test_kv_empty_value);
    provider_validation_test!(kv_store::test_kv_large_value);
    provider_validation_test!(kv_store::test_kv_special_chars_in_key);
    provider_validation_test!(kv_store::test_kv_snapshot_empty);
    provider_validation_test!(kv_store::test_kv_snapshot_cross_execution);
    provider_validation_test!(kv_store::test_kv_prune_current_execution_protected);
    provider_validation_test!(kv_store::test_kv_delete_instance_with_children);
    provider_validation_test!(kv_store::test_kv_clear_isolation);
    provider_validation_test!(kv_store::test_kv_delta_snapshot_excludes_current_execution);
    provider_validation_test!(kv_store::test_kv_delta_snapshot_includes_completed_execution);
    provider_validation_test!(kv_store::test_kv_delta_client_reads_merged);
    provider_validation_test!(kv_store::test_kv_delta_tombstone_overrides_store);
    provider_validation_test!(kv_store::test_kv_delta_clear_all_tombstones_store);
    provider_validation_test!(kv_store::test_kv_delta_merged_on_completion);
    provider_validation_test!(kv_store::test_kv_delta_merged_on_can);
    provider_validation_test!(kv_store::test_kv_delta_delete_instance_cascades);
    provider_validation_test!(kv_store::test_kv_delta_prune_untouched_key_survives);
}
