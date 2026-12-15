// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use chrono::{DateTime, Utc};
use duroxide::provider_validation::long_polling;
use duroxide::providers::{
    DispatcherCapabilityFilter, ExecutionMetadata, Provider, SessionFetchConfig, TagFilter,
    WorkItem,
};
use duroxide_pg::{LongPollConfig, MigrationPolicy, PostgresProvider, ProviderConfig};
use futures_util::FutureExt;
use sqlx::postgres::{types::Oid, PgPoolOptions};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

#[path = "deadlocks/harness.rs"]
mod harness;

const LOCK: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_secs(5);

fn database_url() -> String {
    dotenvy::dotenv().ok();
    std::env::var("DATABASE_URL").expect("DATABASE_URL must be set")
}

fn schema_name() -> String {
    format!("lp_{}", uuid::Uuid::new_v4().simple())
}

fn polling_config(enabled: bool) -> LongPollConfig {
    let mut config = LongPollConfig::default();
    config.enabled = enabled;
    config
}

fn activity(instance: &str, session: Option<&str>, tag: Option<&str>) -> WorkItem {
    WorkItem::ActivityExecute {
        instance: instance.to_string(),
        execution_id: 1,
        id: 1,
        name: "Test".to_string(),
        input: String::new(),
        session_id: session.map(str::to_string),
        tag: tag.map(str::to_string),
    }
}

#[derive(Clone, Copy, Debug)]
enum Queue {
    Orchestration,
    Worker,
}

#[derive(Debug)]
struct Claim {
    token: String,
    attempt: u32,
}

impl Queue {
    fn table(self) -> &'static str {
        match self {
            Self::Orchestration => "orchestrator_queue",
            Self::Worker => "worker_queue",
        }
    }

    fn fetch_name(self) -> &'static str {
        match self {
            Self::Orchestration => "fetch_orchestration_item",
            Self::Worker => "fetch_work_item",
        }
    }

    async fn enqueue(self, fixture: &Fixture, instance: &str, delay: Option<Duration>) {
        match self {
            Self::Orchestration => fixture
                .provider
                .enqueue_for_orchestrator(
                    WorkItem::StartOrchestration {
                        instance: instance.to_string(),
                        orchestration: "Test".to_string(),
                        version: Some("1.0.0".to_string()),
                        input: String::new(),
                        parent_instance: None,
                        parent_id: None,
                        parent_execution_id: None,
                        execution_id: 1,
                    },
                    delay,
                )
                .await
                .unwrap(),
            Self::Worker => {
                if let Some(delay) = delay {
                    // The worker enqueue API has no initial-delay parameter.
                    let now = Utc::now();
                    sqlx::query(&format!(
                        "INSERT INTO {}.worker_queue \
                         (work_item, visible_at, created_at, instance_id, execution_id, activity_id) \
                         VALUES ($1, $2, $3, $4, 1, 1)",
                        fixture.schema
                    ))
                    .bind(serde_json::to_string(&activity(instance, None, None)).unwrap())
                    .bind(now + chrono::Duration::from_std(delay).unwrap())
                    .bind(now)
                    .bind(instance)
                    .execute(&fixture.control)
                    .await
                    .unwrap();
                } else {
                    fixture
                        .provider
                        .enqueue_for_worker(activity(instance, None, None))
                        .await
                        .unwrap();
                }
            }
        }
    }

    async fn fetch(self, provider: &PostgresProvider, timeout: Duration) -> Option<Claim> {
        self.fetch_with_lock(provider, LOCK, timeout).await
    }

    async fn fetch_with_lock(
        self,
        provider: &PostgresProvider,
        lock_timeout: Duration,
        poll_timeout: Duration,
    ) -> Option<Claim> {
        match self {
            Self::Orchestration => provider
                .fetch_orchestration_item(lock_timeout, poll_timeout, None)
                .await
                .unwrap()
                .map(|(_, token, attempt)| Claim { token, attempt }),
            Self::Worker => provider
                .fetch_work_item(lock_timeout, poll_timeout, None, &TagFilter::Any)
                .await
                .unwrap()
                .map(|(_, token, attempt)| Claim { token, attempt }),
        }
    }

    async fn abandon(self, provider: &PostgresProvider, token: &str, delay: Option<Duration>) {
        match self {
            Self::Orchestration => provider
                .abandon_orchestration_item(token, delay, false)
                .await
                .unwrap(),
            Self::Worker => provider
                .abandon_work_item(token, delay, false)
                .await
                .unwrap(),
        }
    }

    async fn ack(self, provider: &PostgresProvider, token: &str) {
        match self {
            Self::Orchestration => provider
                .ack_orchestration_item(
                    token,
                    1,
                    vec![],
                    vec![],
                    vec![],
                    ExecutionMetadata::default(),
                    vec![],
                )
                .await
                .unwrap(),
            Self::Worker => provider.ack_work_item(token, None).await.unwrap(),
        }
    }
}

struct Fixture {
    provider: Arc<PostgresProvider>,
    control: PgPool,
    schema: String,
}

impl Fixture {
    async fn new(config: LongPollConfig) -> Self {
        Self::with_schema(config, schema_name()).await
    }

    async fn enabled() -> Self {
        let mut config = polling_config(true);
        config.timer_grace_period = Duration::from_millis(20);
        Self::new(config).await
    }

    async fn with_schema(long_poll: LongPollConfig, schema: String) -> Self {
        let enabled = long_poll.enabled;
        let application = format!("lp_fixture_{}", uuid::Uuid::new_v4().simple());
        let mut url = url::Url::parse(&database_url()).unwrap();
        url.query_pairs_mut()
            .append_pair("application_name", &application);
        let mut config = ProviderConfig::url(url.as_str());
        config.schema_name = Some(schema.clone());
        config.long_poll = long_poll;
        let provider = Arc::new(PostgresProvider::new_with_config(config).await.unwrap());
        let control = PgPoolOptions::new()
            .max_connections(2)
            .connect(&database_url())
            .await
            .unwrap();
        let fixture = Self {
            provider,
            control,
            schema,
        };
        if enabled {
            fixture
                .wait_for_query("COMMIT", None, Some(&application))
                .await;
            tokio::task::yield_now().await;
        }
        fixture
    }

    async fn wait_for_query(
        &self,
        query: &str,
        since: Option<DateTime<Utc>>,
        application: Option<&str>,
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let seen: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() AND state = 'idle' \
                 AND strpos(query, $1) > 0 AND ($2::TIMESTAMPTZ IS NULL OR query_start >= $2) \
                 AND ($3::TEXT IS NULL OR application_name = $3))",
            )
            .bind(query)
            .bind(since)
            .bind(application)
            .fetch_one(&self.control)
            .await
            .unwrap();
            if seen {
                return;
            }
            assert!(Instant::now() < deadline, "query was not observed: {query}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn stamp(&self) -> DateTime<Utc> {
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&self.control)
            .await
            .unwrap()
    }

    async fn wait_for_blocked_refresh(&self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                 WHERE wait_event_type = 'Lock' AND strpos(query, $1) > 0)",
            )
            .bind(format!("FROM {}.orchestrator_queue", self.schema))
            .fetch_one(&self.control)
            .await
            .unwrap();
            if blocked {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "refresh did not block on the test lock"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn waiting_fetch(&self, queue: Queue) -> JoinHandle<Option<Claim>> {
        let since = self.stamp().await;
        let provider = self.provider.clone();
        let fetch = tokio::spawn(async move { queue.fetch(&provider, POLL).await });
        self.wait_for_query(
            &format!("{}.{}", self.schema, queue.fetch_name()),
            Some(since),
            None,
        )
        .await;
        assert!(
            !fetch.is_finished(),
            "fetch must be waiting before the producer acts"
        );
        fetch
    }

    async fn channel(&self, queue: Queue) -> String {
        let oid: Oid = sqlx::query_scalar("SELECT $1::TEXT::REGCLASS::OID")
            .bind(format!("{}.{}", self.schema, queue.table()))
            .fetch_one(&self.control)
            .await
            .unwrap();
        format!("duroxide_pg_{}", oid.0)
    }

    async fn listener_pid(&self) -> Option<i32> {
        let channel = format!("\"{}\"", self.channel(Queue::Worker).await);
        sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity WHERE datname = current_database() \
             AND query LIKE 'LISTEN%' AND strpos(query, $1) > 0",
        )
        .bind(channel)
        .fetch_optional(&self.control)
        .await
        .unwrap()
    }

    async fn cleanup(self) {
        let pool = self.provider.pool().clone();
        drop(self.provider);
        tokio::time::timeout(Duration::from_secs(5), pool.close())
            .await
            .expect("listener and refresh must release pooled connections");
        sqlx::query(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema))
            .execute(&self.control)
            .await
            .unwrap();
        self.control.close().await;
    }
}

async fn claimed(fetch: JoinHandle<Option<Claim>>) -> Claim {
    tokio::time::timeout(Duration::from_secs(3), fetch)
        .await
        .expect("notification/timer must beat the five-second polling fallback")
        .expect("fetch task")
        .expect("work must be found")
}

#[tokio::test]
async fn default_and_zero_timeout_preserve_short_polling() {
    for enabled in [false, true] {
        let fixture = Fixture::new(polling_config(enabled)).await;
        if !enabled {
            long_polling::test_short_poll_returns_immediately(
                fixture.provider.as_ref(),
                Duration::from_millis(500),
            )
            .await;
            long_polling::test_short_poll_work_item_returns_immediately(
                fixture.provider.as_ref(),
                Duration::from_millis(500),
            )
            .await;
            assert!(fixture.listener_pid().await.is_none());
        }
        for queue in [Queue::Orchestration, Queue::Worker] {
            let start = Instant::now();
            assert!(queue
                .fetch(&fixture.provider, Duration::ZERO)
                .await
                .is_none());
            assert!(start.elapsed() < Duration::from_secs(1));
        }
        fixture.cleanup().await;
    }
}

#[tokio::test]
async fn orchestration_fetch_rejects_leases_shorter_than_one_millisecond() {
    let fixture = Fixture::enabled().await;
    assert!(fixture
        .provider
        .fetch_orchestration_item(Duration::from_millis(1), Duration::ZERO, None)
        .await
        .unwrap()
        .is_none());

    Queue::Orchestration
        .enqueue(&fixture, "short-lease", None)
        .await;
    for (lease, poll) in [
        (Duration::ZERO, Duration::ZERO),
        (Duration::from_nanos(999_999), POLL),
    ] {
        let error = fixture
            .provider
            .fetch_orchestration_item(lease, poll, None)
            .now_or_never()
            .expect("invalid lease must fail before database I/O or polling")
            .unwrap_err();
        assert!(!error.is_retryable(), "{error}");
        assert!(error.message.contains("lock_timeout"), "{error}");
    }
    fixture.cleanup().await;
}

#[tokio::test]
async fn enabled_provider_satisfies_upstream_long_poll_contract() {
    let fixture = Fixture::enabled().await;
    long_polling::test_long_poll_waits_for_timeout(fixture.provider.as_ref()).await;
    long_polling::test_long_poll_work_item_waits_for_timeout(fixture.provider.as_ref()).await;
    long_polling::test_fetch_respects_timeout_upper_bound(fixture.provider.as_ref()).await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn existing_work_returns_without_waiting() {
    let fixture = Fixture::enabled().await;
    for queue in [Queue::Orchestration, Queue::Worker] {
        queue.enqueue(&fixture, &fixture.schema, None).await;
        let start = Instant::now();
        let claim = queue.fetch(&fixture.provider, POLL).await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
        queue.ack(&fixture.provider, &claim.token).await;
    }
    fixture.cleanup().await;
}

#[tokio::test]
async fn long_poll_construction_leaves_a_warm_fetch_connection() {
    let schema = schema_name();
    let mut config = ProviderConfig::url(database_url());
    config.schema_name = Some(schema.clone());
    config.long_poll.enabled = true;
    let provider = Arc::new(PostgresProvider::new_with_config(config).await.unwrap());
    let connections = provider.pool().size();
    let control = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url())
        .await
        .unwrap();
    Fixture {
        provider,
        control,
        schema,
    }
    .cleanup()
    .await;
    assert!(
        connections >= 2,
        "LISTEN must not consume the only warm connection: {connections}"
    );
}

#[tokio::test]
async fn expired_claims_wake_fetches_before_the_poll_timeout() {
    let mut failures = Vec::new();
    for queue in [Queue::Orchestration, Queue::Worker] {
        for claim_before_listener in [false, true] {
            let owner = Fixture::new(polling_config(false)).await;
            let waiter = if claim_before_listener {
                None
            } else {
                Some(Fixture::with_schema(polling_config(true), owner.schema.clone()).await)
            };
            queue.enqueue(&owner, "crashed-owner", None).await;
            let first = queue
                .fetch_with_lock(&owner.provider, Duration::from_secs(1), Duration::ZERO)
                .await
                .unwrap();
            let waiter = match waiter {
                Some(waiter) => waiter,
                None => Fixture::with_schema(polling_config(true), owner.schema.clone()).await,
            };
            let pool = owner.provider.pool().clone();
            drop(owner.provider);
            pool.close().await;
            owner.control.close().await;
            let before: (String, i64, i32) = sqlx::query_as(&format!(
                "SELECT lock_token, locked_until, attempt_count FROM {}.{}",
                waiter.schema,
                queue.table(),
            ))
            .fetch_one(&waiter.control)
            .await
            .unwrap();
            assert_eq!(before.0, first.token);
            assert_eq!(before.2, 1);
            let result = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(claim) =
                        queue.fetch(&waiter.provider, Duration::from_secs(10)).await
                    {
                        break claim;
                    }
                }
            })
            .await;
            let after: (String, i64, i32) = sqlx::query_as(&format!(
                "SELECT lock_token, locked_until, attempt_count FROM {}.{}",
                waiter.schema,
                queue.table(),
            ))
            .fetch_one(&waiter.control)
            .await
            .unwrap();
            waiter.cleanup().await;
            match result {
                Ok(claim) => {
                    assert_ne!(claim.token, first.token);
                    assert_eq!(claim.attempt, 2);
                    assert_eq!(after.0, claim.token);
                    assert!(after.1 > before.1);
                    assert_eq!(after.2, 2);
                }
                Err(error) => {
                    assert_eq!(after, before, "a waiting fetch must not alter the claim");
                    failures.push((queue, claim_before_listener, error));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "lease recovery was delayed: {failures:?}"
    );
}

#[tokio::test]
async fn session_expiry_wakes_a_waiting_new_owner() {
    let fixture = Fixture::enabled().await;
    for instance in ["held-session-item", "waiting-session-item"] {
        fixture
            .provider
            .enqueue_for_worker(activity(instance, Some("expiring-session"), None))
            .await
            .unwrap();
    }
    let first = fixture
        .provider
        .fetch_work_item(
            LOCK,
            Duration::ZERO,
            Some(&SessionFetchConfig {
                owner_id: "crashed-session-owner".to_string(),
                lock_timeout: Duration::from_secs(1),
            }),
            &TagFilter::Any,
        )
        .await
        .unwrap()
        .unwrap();
    let recovered = tokio::time::timeout(
        Duration::from_secs(3),
        fixture.provider.fetch_work_item(
            LOCK,
            Duration::from_secs(10),
            Some(&SessionFetchConfig {
                owner_id: "new-session-owner".to_string(),
                lock_timeout: LOCK,
            }),
            &TagFilter::Any,
        ),
    )
    .await;
    let owner: String = sqlx::query_scalar(&format!(
        "SELECT worker_id FROM {}.sessions WHERE session_id = 'expiring-session'",
        fixture.schema,
    ))
    .fetch_one(&fixture.control)
    .await
    .unwrap();
    fixture.cleanup().await;
    let (item, token, attempt) = recovered
        .expect("session expiry must beat the ten-second polling timeout")
        .unwrap()
        .unwrap();
    assert!(matches!(
        item,
        WorkItem::ActivityExecute { instance, .. } if instance == "waiting-session-item"
    ));
    assert_ne!(token, first.1);
    assert_eq!(attempt, 1);
    assert_eq!(owner, "new-session-owner");
}

#[tokio::test]
async fn delayed_abandon_immediately_releases_other_visible_orchestration_messages() {
    let fixture = Fixture::enabled().await;
    Queue::Orchestration
        .enqueue(&fixture, "delayed-abandon", None)
        .await;
    let first = Queue::Orchestration
        .fetch(&fixture.provider, Duration::ZERO)
        .await
        .unwrap();
    fixture
        .provider
        .enqueue_for_orchestrator(
            WorkItem::ExternalRaised {
                instance: "delayed-abandon".to_string(),
                name: "ready".to_string(),
                data: String::new(),
            },
            None,
        )
        .await
        .unwrap();
    let waiting = fixture.waiting_fetch(Queue::Orchestration).await;
    let start = Instant::now();
    Queue::Orchestration
        .abandon(
            &fixture.provider,
            &first.token,
            Some(Duration::from_secs(2)),
        )
        .await;
    let next = claimed(waiting).await;
    let elapsed = start.elapsed();
    Queue::Orchestration
        .ack(&fixture.provider, &next.token)
        .await;
    fixture.cleanup().await;
    assert!(elapsed < Duration::from_secs(1), "release took {elapsed:?}");
    assert_eq!(
        next.attempt, 1,
        "only the already-visible message should be claimed"
    );
}

#[tokio::test]
async fn orphan_cleanup_does_not_put_ready_orchestrations_to_sleep() {
    let producer = Fixture::new(LongPollConfig::default()).await;
    for instance in ["orphan-a", "orphan-b"] {
        producer
            .provider
            .enqueue_for_orchestrator(
                WorkItem::QueueMessage {
                    instance: instance.to_string(),
                    name: "signal".to_string(),
                    data: String::new(),
                },
                None,
            )
            .await
            .unwrap();
    }
    Queue::Orchestration.enqueue(&producer, "ready", None).await;
    let consumer = Fixture::with_schema(polling_config(true), producer.schema.clone()).await;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        consumer.provider.fetch_orchestration_item(LOCK, POLL, None),
    )
    .await;
    consumer.cleanup().await;
    producer.cleanup().await;
    let (item, _, _) = result
        .expect("orphan cleanup must retry ready work rather than wait for another notification")
        .unwrap()
        .expect("ready orchestration");
    assert_eq!(item.instance, "ready");
}

#[tokio::test]
async fn inserts_wake_already_waiting_fetches_for_both_queues() {
    let fixture = Fixture::enabled().await;
    for queue in [Queue::Orchestration, Queue::Worker] {
        let fetch = fixture.waiting_fetch(queue).await;
        queue.enqueue(&fixture, &fixture.schema, None).await;
        let claim = claimed(fetch).await;
        assert_eq!(claim.attempt, 1);
        queue.ack(&fixture.provider, &claim.token).await;
    }
    fixture.cleanup().await;
}

#[tokio::test]
async fn acknowledgment_wakes_another_provider_after_it_consumed_a_locked_instances_notification() {
    let owner = Fixture::new(LongPollConfig::default()).await;
    Queue::Orchestration
        .enqueue(&owner, "same-instance", None)
        .await;
    let first = Queue::Orchestration
        .fetch(&owner.provider, Duration::ZERO)
        .await
        .unwrap();
    let waiter = Fixture::with_schema(polling_config(true), owner.schema.clone()).await;
    let waiting = waiter.waiting_fetch(Queue::Orchestration).await;
    let inserted_after = waiter.stamp().await;
    owner
        .provider
        .enqueue_for_orchestrator(
            WorkItem::ExternalRaised {
                instance: "same-instance".to_string(),
                name: "event".to_string(),
                data: "arrived during the turn".to_string(),
            },
            None,
        )
        .await
        .unwrap();
    waiter
        .wait_for_query(
            &format!("{}.fetch_orchestration_item", waiter.schema),
            Some(inserted_after),
            None,
        )
        .await;
    assert!(!waiting.is_finished(), "the instance is still locked");
    owner
        .provider
        .ack_orchestration_item(
            &first.token,
            1,
            vec![],
            vec![],
            vec![],
            ExecutionMetadata {
                orchestration_name: Some("Test".to_string()),
                orchestration_version: Some("1.0.0".to_string()),
                ..Default::default()
            },
            vec![],
        )
        .await
        .unwrap();
    let next = claimed(waiting).await;
    assert_eq!(next.attempt, 1);
    Queue::Orchestration
        .ack(&waiter.provider, &next.token)
        .await;
    waiter.cleanup().await;
    owner.cleanup().await;
}

#[tokio::test]
async fn orchestration_claims_announce_only_expiry_but_acknowledgments_notify() {
    let fixture = Fixture::enabled().await;
    let mut listener = sqlx::postgres::PgListener::connect_with(&fixture.control)
        .await
        .unwrap();
    listener
        .listen(&fixture.channel(Queue::Orchestration).await)
        .await
        .unwrap();
    Queue::Orchestration
        .enqueue(&fixture, "claim-and-ack", None)
        .await;
    tokio::time::timeout(Duration::from_secs(3), listener.recv())
        .await
        .unwrap()
        .unwrap();
    let claim = Queue::Orchestration
        .fetch(&fixture.provider, Duration::ZERO)
        .await
        .unwrap();
    let notification = tokio::time::timeout(Duration::from_secs(3), listener.recv())
        .await
        .unwrap()
        .unwrap();
    let deadline: i64 = sqlx::query_scalar(&format!(
        "SELECT locked_until FROM {}.instance_locks WHERE lock_token = $1",
        fixture.schema,
    ))
    .bind(&claim.token)
    .fetch_one(&fixture.control)
    .await
    .unwrap();
    assert_eq!(notification.payload().parse::<i64>().unwrap(), deadline);
    assert!(deadline > Utc::now().timestamp_millis());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.recv())
            .await
            .is_err(),
        "claiming work must not emit an availability notification",
    );
    Queue::Orchestration
        .ack(&fixture.provider, &claim.token)
        .await;
    let notification = tokio::time::timeout(Duration::from_secs(3), listener.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(notification.payload(), "0");
    drop(listener);
    fixture.cleanup().await;
}

#[tokio::test]
async fn late_orchestration_claim_publishes_only_the_final_deadline() -> anyhow::Result<()> {
    let queue = Queue::Orchestration;
    let lease = Duration::from_secs(2);
    for enabled in [false, true] {
        let fixture = Fixture::new(polling_config(enabled)).await;
        let schema = &fixture.schema;
        let channel = fixture.channel(queue).await;
        for (blocker, loading_history) in [
            (
                format!("SELECT 1 FROM {schema}.instance_locks FOR UPDATE"),
                false,
            ),
            // The other message passes SKIP LOCKED, but the claim needs both.
            (
                format!("SELECT 1 FROM {schema}.orchestrator_queue ORDER BY id LIMIT 1 FOR UPDATE"),
                false,
            ),
            (
                format!("LOCK TABLE {schema}.history IN ACCESS EXCLUSIVE MODE"),
                true,
            ),
        ] {
            let instance = uuid::Uuid::new_v4().to_string();
            queue.enqueue(&fixture, &instance, None).await;
            queue.enqueue(&fixture, &instance, None).await;
            let first = queue
                .fetch_with_lock(&fixture.provider, Duration::from_millis(20), Duration::ZERO)
                .await
                .unwrap();
            let old = harness::read_lease(&fixture.control, schema, &instance)
                .await
                .unwrap();
            assert_eq!(first.attempt, 1);
            harness::timed(
                "initial expiry",
                harness::sleep_until_database_time(&fixture.control, old.locked_until),
            )
            .await;

            let mut listener = sqlx::postgres::PgListener::connect(&database_url()).await?;
            let mut gate = fixture.control.begin().await?;
            sqlx::query(&blocker).execute(&mut *gate).await?;
            let release = async {
                harness::wait_for_call_to_wait(&fixture.control, schema, queue.fetch_name(), false)
                    .await;
                if loading_history {
                    // Already visible by the caller's clock, but not in the
                    // batch it read. The final update must not claim it.
                    sqlx::query(&format!(
                        "INSERT INTO {schema}.orchestrator_queue (instance_id, work_item, visible_at, created_at)
                         SELECT instance_id, work_item, visible_at, created_at FROM {schema}.orchestrator_queue
                         WHERE instance_id = $1 LIMIT 1"
                    ))
                    .bind(&instance)
                    .execute(&fixture.control)
                    .await?;
                }
                listener.listen(&channel).await?;
                tokio::time::sleep(lease + Duration::from_millis(250)).await;
                gate.rollback().await
            };
            let fetch = queue.fetch_with_lock(&fixture.provider, lease, Duration::ZERO);
            let (claim, released) =
                harness::timed(&blocker, async { tokio::join!(fetch, release) }).await;
            released?;
            let claim = claim.expect("reclaim the expired messages");
            assert_ne!(claim.token, first.token);
            assert_eq!(claim.attempt, 2);
            let mut current = harness::read_lease(&fixture.control, schema, &instance)
                .await
                .unwrap();
            assert_eq!(current.token, claim.token);
            if loading_history {
                assert_eq!(current.queue.pop(), Some((None, None)));
            }
            current.assert_queue_matches();
            let attempts: Vec<i32> = sqlx::query_scalar(&format!(
                "SELECT attempt_count FROM {schema}.orchestrator_queue WHERE lock_token = $1"
            ))
            .bind(&claim.token)
            .fetch_all(&fixture.control)
            .await?;
            assert_eq!(attempts, [2, 2]);
            assert!(
                current.locked_until > harness::database_now_ms(&fixture.control).await,
                "{blocker}"
            );
            queue.ack(&fixture.provider, &claim.token).await;
            let pending = harness::read_queue(&fixture.control, schema, &instance).await;
            assert_eq!(pending.len(), usize::from(loading_history));
            if enabled {
                let hint = tokio::time::timeout(POLL, listener.recv()).await??;
                assert_eq!(
                    hint.payload(),
                    current.locked_until.to_string(),
                    "{blocker}"
                );
                let ack = tokio::time::timeout(POLL, listener.recv()).await??;
                assert_eq!(ack.payload(), "0", "unexpected second claim hint");
            } else {
                assert!(
                    tokio::time::timeout(Duration::from_millis(100), listener.recv())
                        .await
                        .is_err()
                );
            }
            if loading_history {
                let next = queue
                    .fetch(&fixture.provider, Duration::ZERO)
                    .await
                    .unwrap();
                assert_eq!(next.attempt, 1);
                queue.ack(&fixture.provider, &next.token).await;
            }
        }
        fixture.cleanup().await;
    }
    Ok(())
}

// Delay only the final publication, not the earlier attempt_count update.
// The sequence counts writes even when their transactions roll back.
async fn delay_final_publication(fixture: &Fixture, suppressed: bool) -> anyhow::Result<()> {
    let schema = &fixture.schema;
    sqlx::raw_sql(&format!(
        "CREATE SEQUENCE {schema}.publications;
         CREATE FUNCTION {schema}.delay_publication() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_sleep(CASE WHEN nextval('{schema}.publications') = 1 THEN 2.25 ELSE 0.2 END);
             RETURN NEW;
         END $$;
         CREATE TRIGGER zz_delay_publication AFTER UPDATE OF locked_until ON {schema}.orchestrator_queue
         FOR EACH ROW WHEN (NEW.lock_token IS NOT NULL AND OLD.lock_token IS DISTINCT FROM NEW.lock_token
             AND (current_setting('duroxide_pg.suppress_notifications', true) IS NOT DISTINCT FROM 'on') = {suppressed})
         EXECUTE FUNCTION {schema}.delay_publication();"
    ))
    .execute(&fixture.control)
    .await?;
    Ok(())
}

#[tokio::test]
async fn expired_publication_rolls_back_the_attempt_and_notification() -> anyhow::Result<()> {
    let fixture = Fixture::enabled().await;
    let schema = &fixture.schema;
    let queue = Queue::Orchestration;
    queue.enqueue(&fixture, "final-write", None).await;
    delay_final_publication(&fixture, false).await?;
    let mut listener = sqlx::postgres::PgListener::connect(&database_url()).await?;
    listener.listen(&fixture.channel(queue).await).await?;
    let claim = queue
        .fetch_with_lock(&fixture.provider, Duration::from_secs(2), Duration::ZERO)
        .await
        .expect("retry after the first publication expired");
    assert_eq!(claim.attempt, 1);
    let lease = harness::read_lease(&fixture.control, schema, "final-write")
        .await
        .unwrap();
    lease.assert_queue_matches();
    assert_eq!(claim.token, lease.token);
    queue.ack(&fixture.provider, &claim.token).await;
    let publications = format!("SELECT last_value FROM {schema}.publications");
    let count: i64 = sqlx::query_scalar(&publications)
        .fetch_one(&fixture.control)
        .await?;
    assert_eq!(count, 2);
    let hint = tokio::time::timeout(POLL, listener.recv()).await??;
    assert_eq!(
        hint.payload(),
        lease.locked_until.to_string(),
        "aborted expiry leaked"
    );
    let ack = tokio::time::timeout(POLL, listener.recv()).await??;
    assert_eq!(ack.payload(), "0");
    drop(listener);

    queue.enqueue(&fixture, "persistent-delay", None).await;
    let result = harness::timed(
        "exhaust the fetch retry budget",
        fixture
            .provider
            .fetch_orchestration_item(Duration::from_millis(50), Duration::ZERO, None),
    )
    .await;
    assert!(result
        .expect_err("every publication expired")
        .is_retryable());
    let total: i64 = sqlx::query_scalar(&publications)
        .fetch_one(&fixture.control)
        .await?;
    assert_eq!(
        total - count,
        4,
        "one initial call and at most three retries"
    );

    let error = sqlx::query(&format!(
        "SELECT * FROM {schema}.fetch_orchestration_item(
            (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint + 60000, 50)"
    ))
    .execute(&fixture.control)
    .await
    .expect_err("the expiry check must account for caller skew");
    assert_eq!(harness::sqlstate(&error).as_deref(), Some("DX001"));
    let untouched: bool = sqlx::query_scalar(&format!(
        "SELECT attempt_count = 0 AND lock_token IS NULL AND locked_until IS NULL
                AND NOT EXISTS (SELECT FROM {schema}.instance_locks)
         FROM {schema}.orchestrator_queue WHERE instance_id = 'persistent-delay'"
    ))
    .fetch_one(&fixture.control)
    .await?;
    assert!(
        untouched,
        "an aborted fetch left a token or charged an attempt"
    );
    fixture.cleanup().await;
    Ok(())
}

#[tokio::test]
async fn renewed_claims_are_not_recovered_at_the_original_expiry() {
    for queue in [Queue::Orchestration, Queue::Worker] {
        let fixture = Fixture::enabled().await;
        queue.enqueue(&fixture, "renewed", None).await;
        let first = queue
            .fetch_with_lock(&fixture.provider, Duration::from_secs(1), Duration::ZERO)
            .await
            .unwrap();
        match queue {
            Queue::Orchestration => fixture
                .provider
                .renew_orchestration_item_lock(&first.token, Duration::from_secs(2))
                .await
                .unwrap(),
            Queue::Worker => fixture
                .provider
                .renew_work_item_lock(&first.token, Duration::from_secs(2))
                .await
                .unwrap(),
        }
        let start = Instant::now();
        let second = claimed(fixture.waiting_fetch(queue).await).await;
        assert!(start.elapsed() >= Duration::from_millis(1800));
        assert_ne!(first.token, second.token);
        assert_eq!(second.attempt, 2);
        queue.ack(&fixture.provider, &second.token).await;
        fixture.cleanup().await;
    }
}

#[tokio::test]
async fn delayed_inserts_and_successive_timers_wake_both_queues() {
    for (queue, second_fetch_delay) in [
        (Queue::Orchestration, Duration::ZERO),
        (Queue::Worker, Duration::ZERO),
        (Queue::Orchestration, Duration::from_secs(1)),
        (Queue::Worker, Duration::from_secs(1)),
    ] {
        let fixture = Fixture::enabled().await;
        let fetch = fixture.waiting_fetch(queue).await;
        let start = Instant::now();
        queue
            .enqueue(&fixture, "first", Some(Duration::from_millis(300)))
            .await;
        queue
            .enqueue(&fixture, "second", Some(Duration::from_millis(700)))
            .await;
        let first = claimed(fetch).await;
        assert!(start.elapsed() >= Duration::from_millis(300));
        queue.ack(&fixture.provider, &first.token).await;
        tokio::time::sleep(second_fetch_delay).await;
        let provider = fixture.provider.clone();
        let next = tokio::spawn(async move { queue.fetch(&provider, POLL).await });
        let second = claimed(next).await;
        assert!(start.elapsed() >= Duration::from_millis(700));
        queue.ack(&fixture.provider, &second.token).await;
        fixture.cleanup().await;
    }
}

#[tokio::test]
async fn abandon_wakes_waiters_with_and_without_visibility_changes() {
    for queue in [Queue::Orchestration, Queue::Worker] {
        for delay in [None, Some(Duration::from_millis(300))] {
            let fixture = Fixture::enabled().await;
            queue.enqueue(&fixture, &fixture.schema, None).await;
            let first = queue
                .fetch(&fixture.provider, Duration::ZERO)
                .await
                .unwrap();
            let waiting = fixture.waiting_fetch(queue).await;
            let start = Instant::now();
            queue.abandon(&fixture.provider, &first.token, delay).await;
            let second = claimed(waiting).await;
            assert_eq!(second.attempt, 2);
            if let Some(delay) = delay {
                assert!(start.elapsed() >= delay);
            }
            queue.ack(&fixture.provider, &second.token).await;
            fixture.cleanup().await;
        }
    }
}

#[tokio::test]
async fn refresh_recovers_ready_and_future_work_without_notifications() {
    for queue in [Queue::Orchestration, Queue::Worker] {
        for delay in [None, Some(Duration::from_millis(300))] {
            let mut config = polling_config(true);
            config.notifier_poll_interval = Duration::from_millis(100);
            config.timer_grace_period = Duration::from_millis(20);
            let fixture = Fixture::new(config).await;
            sqlx::query(&format!(
                "ALTER TABLE {}.{} DISABLE TRIGGER USER",
                fixture.schema,
                queue.table()
            ))
            .execute(&fixture.control)
            .await
            .unwrap();
            let waiting = fixture.waiting_fetch(queue).await;
            let start = Instant::now();
            queue.enqueue(&fixture, &fixture.schema, delay).await;
            let claim = claimed(waiting).await;
            if let Some(delay) = delay {
                assert!(start.elapsed() >= delay);
            }
            queue.ack(&fixture.provider, &claim.token).await;
            fixture.cleanup().await;
        }
    }
}

#[tokio::test]
async fn reconnect_recovers_missed_work_and_resubscribes_both_channels() {
    for queue in [Queue::Orchestration, Queue::Worker] {
        let fixture = Fixture::enabled().await;
        let waiting = fixture.waiting_fetch(queue).await;
        let old_pid = fixture.listener_pid().await.expect("listener must exist");
        let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
            .bind(old_pid)
            .fetch_one(&fixture.control)
            .await
            .unwrap();
        assert!(terminated);
        queue.enqueue(&fixture, "during-disconnect", None).await;
        let claim = claimed(waiting).await;
        queue.ack(&fixture.provider, &claim.token).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if fixture
                .listener_pid()
                .await
                .is_some_and(|pid| pid != old_pid)
            {
                break;
            }
            assert!(Instant::now() < deadline, "listener did not reconnect");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let waiting = fixture.waiting_fetch(queue).await;
        queue.enqueue(&fixture, "after-reconnect", None).await;
        let claim = claimed(waiting).await;
        queue.ack(&fixture.provider, &claim.token).await;
        fixture.cleanup().await;
    }
}

#[tokio::test]
async fn cancelled_fetch_does_not_consume_later_notifications() {
    let fixture = Fixture::enabled().await;
    for queue in [Queue::Orchestration, Queue::Worker] {
        let cancelled = fixture.waiting_fetch(queue).await;
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        let waiting = fixture.waiting_fetch(queue).await;
        queue.enqueue(&fixture, &fixture.schema, None).await;
        let claim = claimed(waiting).await;
        queue.ack(&fixture.provider, &claim.token).await;
    }
    fixture.cleanup().await;
}

#[tokio::test]
async fn schema_names_do_not_constrain_notification_channel_length_or_case() {
    for schema in [
        format!("lp_{}{}", uuid::Uuid::new_v4().simple(), "x".repeat(28)),
        format!("LP_{}", uuid::Uuid::new_v4().simple()),
    ] {
        let fixture = Fixture::with_schema(polling_config(true), schema).await;
        for queue in [Queue::Orchestration, Queue::Worker] {
            assert!(fixture.channel(queue).await.len() < 63);
            let waiting = fixture.waiting_fetch(queue).await;
            queue.enqueue(&fixture, &fixture.schema, None).await;
            let claim = claimed(waiting).await;
            queue.ack(&fixture.provider, &claim.token).await;
        }
        fixture.cleanup().await;
    }
}

#[tokio::test]
async fn notification_timestamp_does_not_round_before_submillisecond_visibility() {
    let fixture = Fixture::enabled().await;
    let mut listener = sqlx::postgres::PgListener::connect_with(&fixture.control)
        .await
        .unwrap();
    listener
        .listen(&fixture.channel(Queue::Worker).await)
        .await
        .unwrap();
    sqlx::query(&format!(
        "INSERT INTO {}.worker_queue (work_item, visible_at, created_at) \
         VALUES ($1, '2100-01-01 00:00:00.000001+00', now())",
        fixture.schema,
    ))
    .bind(serde_json::to_string(&activity("fractional", None, None)).unwrap())
    .execute(&fixture.control)
    .await
    .unwrap();
    let notification = tokio::time::timeout(Duration::from_secs(3), listener.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(notification.payload(), "4102444800001");
    drop(listener);
    fixture.cleanup().await;
}

#[tokio::test]
async fn disabled_producer_wakes_verify_only_consumer() {
    let fixture = Fixture::enabled().await;
    let mut producer_config = ProviderConfig::url(database_url());
    producer_config.schema_name = Some(fixture.schema.clone());
    producer_config.migration_policy = MigrationPolicy::VerifyOnly;
    let producer = PostgresProvider::new_with_config(producer_config)
        .await
        .unwrap();
    let mut config = ProviderConfig::url(database_url());
    config.schema_name = Some(fixture.schema.clone());
    config.migration_policy = MigrationPolicy::VerifyOnly;
    config.long_poll.enabled = true;
    let consumer = Arc::new(PostgresProvider::new_with_config(config).await.unwrap());
    let since = fixture.stamp().await;
    let waiting = {
        let consumer = consumer.clone();
        tokio::spawn(async move { Queue::Worker.fetch(&consumer, POLL).await })
    };
    fixture
        .wait_for_query(
            &format!("{}.fetch_work_item", fixture.schema),
            Some(since),
            None,
        )
        .await;
    producer
        .enqueue_for_worker(activity("mixed-config", None, None))
        .await
        .unwrap();
    let claim = claimed(waiting).await;
    Queue::Worker.ack(&consumer, &claim.token).await;
    let pool = consumer.pool().clone();
    drop(consumer);
    pool.close().await;
    let pool = producer.pool().clone();
    drop(producer);
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn notification_upgrade_preserves_activation_and_limits_suppression_to_one_transaction() {
    let pool = harness::raw_pool(&database_url()).await;
    let schema = schema_name();
    harness::migrate_through(&pool, &schema, 30).await;
    sqlx::query(&format!(
        "ALTER TABLE {schema}.worker_queue ENABLE TRIGGER trg_notify_worker_work"
    ))
    .execute(&pool)
    .await
    .unwrap();

    let states = || {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT c.relname::text, t.tgname::text, t.tgenabled::text
             FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
             WHERE c.relnamespace = $1::regnamespace AND NOT t.tgisinternal
               AND t.tgname LIKE 'trg_notify_%' ORDER BY c.relname, t.tgname",
        )
        .bind(&schema)
        .fetch_all(&pool)
    };
    let before = states().await.unwrap();
    assert_eq!(before.len(), 6);
    for (_, name, state) in &before {
        assert_eq!(
            state,
            if name == "trg_notify_worker_work" {
                "O"
            } else {
                "D"
            }
        );
    }
    let fixture = Fixture::with_schema(LongPollConfig::default(), schema.clone()).await;
    assert_eq!(states().await.unwrap(), before);
    let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
        .await
        .unwrap();
    listener
        .listen(&fixture.channel(Queue::Worker).await)
        .await
        .unwrap();
    // Use one connection for both commits. A skipped write, a leaked setting,
    // or a trigger disabled by the upgrade must not look like recovery.
    sqlx::raw_sql(&format!(
        "BEGIN;
         SET LOCAL duroxide_pg.suppress_notifications = 'on';
         INSERT INTO {schema}.worker_queue (work_item, visible_at, created_at)
             VALUES ('first', to_timestamp(1), now());
         COMMIT;
         INSERT INTO {schema}.worker_queue (work_item, visible_at, created_at)
             VALUES ('second', to_timestamp(2), now());"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let wake = tokio::time::timeout(POLL, listener.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.payload(), "2000");
    let rows: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT work_item FROM {schema}.worker_queue ORDER BY id"
    ))
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, ["first", "second"]);
    drop(listener);
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn program_limit_in_a_user_trigger_is_not_retried() {
    let fixture = Fixture::enabled().await;
    let schema = &fixture.schema;
    // The sequence advances even on rollback. Any retry would succeed and
    // mask this error, whose SQLSTATE and text match the server's queue error.
    sqlx::raw_sql(&format!(
        "CREATE FUNCTION {schema}.reject_first_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             RAISE EXCEPTION 'too many notifications in the NOTIFY queue' USING ERRCODE = '54000';
         END $$;
         CREATE TRIGGER reject_first_insert BEFORE INSERT ON {schema}.worker_queue
         FOR EACH ROW WHEN (NEW.id = 1) EXECUTE FUNCTION {schema}.reject_first_insert();"
    ))
    .execute(&fixture.control)
    .await
    .unwrap();
    let item = activity("limit", None, None);
    let error = fixture
        .provider
        .enqueue_for_worker(item.clone())
        .await
        .unwrap_err();
    assert!(!error.is_retryable());
    assert!(error.message.contains("too many notifications"));
    assert!(Queue::Worker
        .fetch(&fixture.provider, Duration::ZERO)
        .await
        .is_none());
    fixture.provider.enqueue_for_worker(item).await.unwrap();
    assert!(Queue::Worker
        .fetch(&fixture.provider, Duration::ZERO)
        .await
        .is_some());
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "requires a private pg_virtualenv with max_notify_queue_pages=64; see migrations/README.md"]
async fn full_notification_queue_does_not_stop_queue_operations() -> anyhow::Result<()> {
    use duroxide::providers::ProviderAdmin;
    use sqlx::Connection;
    use std::path::PathBuf;

    // The queue is cluster-wide. Never use DATABASE_URL or rely on schema isolation here.
    let root = PathBuf::from(std::env::var("PG_CLUSTER_CONF_ROOT")?);
    let version = std::env::var("PGVERSION")?;
    assert!(root
        .join(&version)
        .join("regress/.by_pg_virtualenv")
        .is_file());
    let port: u16 = std::env::var("PGPORT")?.parse()?;
    let url = format!("postgresql://127.0.0.1:{port}/postgres");
    let control = PgPool::connect(&url).await?;
    let mut writer = control.acquire().await?;
    let (data, pages): (String, String) = sqlx::query_as(
        "SELECT current_setting('data_directory'), current_setting('max_notify_queue_pages')",
    )
    .fetch_one(&mut *writer)
    .await?;
    let expected = root
        .parent()
        .unwrap()
        .join("data")
        .join(version)
        .join("regress");
    assert_eq!(PathBuf::from(data), expected);
    assert_eq!(pages, "64");

    let schema = schema_name();
    let mut config = ProviderConfig::url(url);
    config.schema_name = Some(schema.clone());
    config.long_poll.enabled = true;
    let worker = PostgresProvider::new_with_config(config.clone()).await?;
    config.long_poll.enabled = false;
    config.migration_policy = MigrationPolicy::VerifyOnly;
    let fixture = Fixture {
        provider: Arc::new(PostgresProvider::new_with_config(config).await?),
        control,
        schema,
    };

    let mut listener = fixture.control.acquire().await?;
    sqlx::query("LISTEN blocker")
        .execute(&mut *listener)
        .await?;
    let pin = listener.begin().await?;
    // These distinct notifications each need a page. Even the aborted batch
    // occupies space until the listener releases its position.
    let error = sqlx::query(
        "SELECT pg_notify('blocker', repeat('x', current_setting('block_size')::int * 3 / 4) || i)
         FROM generate_series(1, 66) AS i",
    )
    .execute(&mut *writer)
    .await
    .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("54000")
    );

    for queue in [Queue::Orchestration, Queue::Worker] {
        queue.enqueue(&fixture, "pinned", None).await;
        let claim = queue.fetch(&worker, Duration::ZERO).await.unwrap();
        assert_eq!(claim.attempt, 1);
        match queue {
            Queue::Orchestration => {
                worker
                    .renew_orchestration_item_lock(&claim.token, LOCK * 2)
                    .await?;
                let renewed = harness::read_lease(&fixture.control, &fixture.schema, "pinned")
                    .await
                    .unwrap();
                assert_eq!(renewed.token, claim.token);
                renewed.assert_queue_matches();
                let remaining =
                    renewed.locked_until - harness::database_now_ms(&fixture.control).await;
                assert!(
                    (55_000..=61_000).contains(&remaining),
                    "renewal takes seconds: {remaining}ms left"
                );
            }
            Queue::Worker => worker.renew_work_item_lock(&claim.token, LOCK * 2).await?,
        }
        queue.abandon(&worker, &claim.token, None).await;
        let next = queue.fetch(&worker, Duration::ZERO).await.unwrap();
        assert_eq!(next.attempt, 2);
        queue.ack(&worker, &next.token).await;
        assert!(queue.fetch(&worker, Duration::ZERO).await.is_none());
    }

    // Stall the suppressed attempt, not the one that aborts at commit.
    // Rebinding the caller clock between attempts is not enough in this case.
    let ready = harness::advisory_key();
    let key = harness::advisory_key();
    harness::install_pause_trigger_when(
        &fixture.control,
        &fixture.schema,
        "orchestrator_queue",
        "UPDATE OF attempt_count",
        "NEW.instance_id = 'fallback-wait' AND \
         current_setting('duroxide_pg.suppress_notifications', true) = 'on'",
        ready,
        key,
    )
    .await;
    delay_final_publication(&fixture, true).await?;
    let queue = Queue::Orchestration;
    queue.enqueue(&fixture, "fallback-wait", None).await;
    let mut gate = writer.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(key)
        .execute(&mut *gate)
        .await?;
    let release = async {
        harness::wait_for_advisory_holder(&fixture.control, ready).await;
        tokio::time::sleep(Duration::from_millis(2250)).await;
        gate.rollback().await
    };
    let fetch = queue.fetch_with_lock(&worker, Duration::from_secs(2), Duration::ZERO);
    let (claim, released) =
        harness::timed("fallback claim", async { tokio::join!(fetch, release) }).await;
    released?;
    let claim = claim.unwrap();
    assert_eq!(claim.attempt, 1);
    let lease = harness::read_lease(&fixture.control, &fixture.schema, "fallback-wait")
        .await
        .unwrap();
    assert_eq!(lease.token, claim.token);
    lease.assert_queue_matches();
    assert!(lease.locked_until > harness::database_now_ms(&fixture.control).await);
    queue.ack(&worker, &claim.token).await;
    let publications: i64 = sqlx::query_scalar(&format!(
        "SELECT last_value FROM {}.publications",
        fixture.schema
    ))
    .fetch_one(&fixture.control)
    .await?;
    assert_eq!(
        publications, 2,
        "only the second suppressed claim can commit"
    );

    let session = SessionFetchConfig {
        owner_id: "owner".into(),
        lock_timeout: LOCK,
    };
    fixture
        .provider
        .enqueue_for_worker(activity("session", Some("s"), None))
        .await?;
    let (_, token, _) = worker
        .fetch_work_item(LOCK, Duration::ZERO, Some(&session), &TagFilter::Any)
        .await?
        .unwrap();
    assert_eq!(
        worker
            .renew_session_lock(&["owner"], LOCK * 2, LOCK)
            .await?,
        1
    );
    let result = WorkItem::ActivityCompleted {
        instance: "session".into(),
        execution_id: 1,
        id: 1,
        result: "done".into(),
    };
    worker.ack_work_item(&token, Some(result.clone())).await?;
    let (turn, _, _) = worker
        .fetch_orchestration_item(LOCK, Duration::ZERO, None)
        .await?
        .unwrap();
    assert_eq!(turn.messages, vec![result]);
    let deleted = worker
        .delete_instances_atomic(&["session".into()], true)
        .await?;
    assert_eq!(deleted.queue_messages_deleted, 1);

    // Pause this enqueue at the server, then stop polling it until the commit
    // error is in the socket. Disconnect only that writer before the usage
    // probe. Its one fallback must use a different connection.
    {
        let mut gate = writer.begin().await?;
        sqlx::query(&format!(
            "LOCK TABLE {}.worker_queue IN SHARE MODE",
            fixture.schema
        ))
        .execute(&mut *gate)
        .await?;
        let enqueue = fixture
            .provider
            .enqueue_for_worker(activity("probe", None, None));
        tokio::pin!(enqueue);
        let blocked = async {
            loop {
                let pid: Option<i32> = sqlx::query_scalar(
                    "SELECT pid FROM pg_locks WHERE relation = $1::regclass AND NOT granted
                       AND mode = 'RowExclusiveLock' AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
                )
                .bind(format!("{}.worker_queue", fixture.schema))
                .fetch_optional(&mut *gate)
                .await?;
                if let Some(pid) = pid {
                    return Ok::<_, sqlx::Error>(pid);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let pid = tokio::select! {
            result = &mut enqueue => panic!("enqueue bypassed the gate: {result:?}"),
            pid = tokio::time::timeout(POLL, blocked) => pid??,
        };
        gate.rollback().await?;
        tokio::time::timeout(POLL, async {
            loop {
                let killed: Option<bool> = sqlx::query_scalar(
                    "SELECT pg_terminate_backend(pid, 3000) FROM pg_stat_activity
                     WHERE pid = $1 AND state = 'idle' AND strpos(query, $2) > 0",
                )
                .bind(pid)
                .bind(format!("{}.enqueue_worker_work", fixture.schema))
                .fetch_optional(&mut *writer)
                .await?;
                if let Some(killed) = killed {
                    assert!(killed);
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        tokio::time::timeout(POLL, enqueue).await??;
        let rows: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM {}.worker_queue WHERE instance_id = 'probe'",
            fixture.schema
        ))
        .fetch_one(&mut *writer)
        .await?;
        assert_eq!(rows, 1);
    }
    let usage: f64 = sqlx::query_scalar("SELECT pg_notification_queue_usage()")
        .fetch_one(&mut *writer)
        .await?;
    assert_eq!(usage, 1.0);

    let pool = worker.pool().clone();
    drop(worker);
    pool.close().await;
    pin.rollback().await?;
    sqlx::query("UNLISTEN *").execute(&mut *listener).await?;
    drop(listener);
    drop(writer);
    // Don't read usage here: that would clear the stale tail before the provider could.
    let mut observer = sqlx::postgres::PgListener::connect_with(&fixture.control).await?;
    observer
        .listen(&fixture.channel(Queue::Worker).await)
        .await?;
    Queue::Worker.enqueue(&fixture, "recovered", None).await;
    tokio::time::timeout(POLL, observer.recv()).await??;
    drop(observer);
    fixture.cleanup().await;
    Ok(())
}

#[tokio::test]
async fn verify_only_listener_initializes_without_ddl() {
    let fixture = Fixture::enabled().await;
    let mut url = url::Url::parse(&database_url()).unwrap();
    url.query_pairs_mut()
        .append_pair("options", "-c default_transaction_read_only=on");
    let mut config = ProviderConfig::url(url.as_str());
    config.schema_name = Some(fixture.schema.clone());
    config.migration_policy = MigrationPolicy::VerifyOnly;
    config.long_poll.enabled = true;
    let provider = PostgresProvider::new_with_config(config).await.unwrap();
    let pool = provider.pool().clone();
    drop(provider);
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn verify_only_requires_explicit_schema_opt_in() {
    let fixture = Fixture::new(LongPollConfig::default()).await;
    let mut config = ProviderConfig::url(database_url());
    config.schema_name = Some(fixture.schema.clone());
    config.migration_policy = MigrationPolicy::VerifyOnly;
    config.long_poll.enabled = true;
    let error = match PostgresProvider::new_with_config(config).await {
        Ok(_) => panic!("VerifyOnly must not activate notifications"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("ApplyAll"));
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_trigger WHERE tgrelid IN \
         ($1::TEXT::REGCLASS, $2::TEXT::REGCLASS) AND NOT tgisinternal AND tgenabled <> 'D'",
    )
    .bind(format!("{}.orchestrator_queue", fixture.schema))
    .bind(format!("{}.worker_queue", fixture.schema))
    .fetch_one(&fixture.control)
    .await
    .unwrap();
    assert_eq!(active, 0);
    fixture.cleanup().await;
}

#[tokio::test]
async fn pool_closure_wakes_waiters_and_releases_listener() {
    let fixture = Fixture::enabled().await;
    let since = fixture.stamp().await;
    let provider = fixture.provider.clone();
    let waiting = tokio::spawn(async move {
        provider
            .fetch_work_item(LOCK, POLL, None, &TagFilter::Any)
            .await
    });
    fixture
        .wait_for_query(
            &format!("{}.fetch_work_item", fixture.schema),
            Some(since),
            None,
        )
        .await;
    tokio::time::timeout(Duration::from_secs(3), fixture.provider.pool().close())
        .await
        .expect("LISTEN must not prevent pool closure");
    let error = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.is_retryable());
    fixture.cleanup().await;
}

#[tokio::test]
async fn pool_closure_during_reconnect_does_not_leave_fetch_waiting() {
    let fixture = Fixture::enabled().await;
    let pid = fixture.listener_pid().await.unwrap();
    let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .fetch_one(&fixture.control)
        .await
        .unwrap();
    assert!(terminated);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let since = fixture.stamp().await;
    let provider = fixture.provider.clone();
    let waiting = tokio::spawn(async move {
        provider
            .fetch_work_item(LOCK, POLL, None, &TagFilter::Any)
            .await
    });
    fixture
        .wait_for_query(
            &format!("{}.fetch_work_item", fixture.schema),
            Some(since),
            None,
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), fixture.provider.pool().close())
        .await
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("pool closure must wake fetches even during reconnect backoff")
        .unwrap()
        .unwrap_err();
    assert!(error.is_retryable());
    fixture.cleanup().await;
}

#[tokio::test]
async fn ineligible_filters_do_not_wait() {
    let fixture = Fixture::enabled().await;
    let empty = DispatcherCapabilityFilter {
        supported_duroxide_versions: vec![],
    };
    let started = Instant::now();
    assert!(fixture
        .provider
        .fetch_orchestration_item(LOCK, POLL, Some(&empty))
        .await
        .unwrap()
        .is_none());
    assert!(fixture
        .provider
        .fetch_work_item(LOCK, POLL, None, &TagFilter::None)
        .await
        .unwrap()
        .is_none());
    assert!(started.elapsed() < Duration::from_millis(300));
    fixture.cleanup().await;
}

#[tokio::test]
async fn notifications_wake_the_matching_tag_waiter() {
    let fixture = Fixture::enabled().await;
    let since = fixture.stamp().await;
    let mut waits = Vec::new();
    for tag in ["red", "blue"] {
        let provider = fixture.provider.clone();
        waits.push(tokio::spawn(async move {
            provider
                .fetch_work_item(LOCK, POLL, None, &TagFilter::tags([tag]))
                .await
                .unwrap()
        }));
    }
    fixture
        .wait_for_query(
            &format!("{}.fetch_work_item", fixture.schema),
            Some(since),
            None,
        )
        .await;
    fixture
        .provider
        .enqueue_for_worker(activity("blue", None, Some("blue")))
        .await
        .unwrap();
    let blue = tokio::time::timeout(Duration::from_secs(3), waits.pop().unwrap())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(blue.0, activity("blue", None, Some("blue")));
    assert!(!waits[0].is_finished());
    fixture
        .provider
        .enqueue_for_worker(activity("red", None, Some("red")))
        .await
        .unwrap();
    let red = tokio::time::timeout(Duration::from_secs(3), waits.pop().unwrap())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(red.0, activity("red", None, Some("red")));
    fixture.cleanup().await;
}

#[tokio::test]
async fn notifications_wake_the_session_owner_not_just_an_arbitrary_slot() {
    let fixture = Fixture::enabled().await;
    let owner = SessionFetchConfig {
        owner_id: "owner".to_string(),
        lock_timeout: LOCK,
    };
    fixture
        .provider
        .enqueue_for_worker(activity("first", Some("session"), None))
        .await
        .unwrap();
    let (_, token, _) = fixture
        .provider
        .fetch_work_item(LOCK, Duration::ZERO, Some(&owner), &TagFilter::Any)
        .await
        .unwrap()
        .unwrap();
    fixture.provider.ack_work_item(&token, None).await.unwrap();
    let since = fixture.stamp().await;
    let other = {
        let provider = fixture.provider.clone();
        tokio::spawn(async move {
            let session = SessionFetchConfig {
                owner_id: "other".to_string(),
                lock_timeout: LOCK,
            };
            provider
                .fetch_work_item(LOCK, POLL, Some(&session), &TagFilter::Any)
                .await
                .unwrap()
        })
    };
    let eligible = {
        let provider = fixture.provider.clone();
        tokio::spawn(async move {
            provider
                .fetch_work_item(LOCK, POLL, Some(&owner), &TagFilter::Any)
                .await
                .unwrap()
        })
    };
    fixture
        .wait_for_query(
            &format!("{}.fetch_work_item", fixture.schema),
            Some(since),
            None,
        )
        .await;
    fixture
        .provider
        .enqueue_for_worker(activity("second", Some("session"), None))
        .await
        .unwrap();
    let claim = tokio::time::timeout(Duration::from_secs(3), eligible)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(claim.0, activity("second", Some("session"), None));
    assert!(!other.is_finished());
    other.abort();
    assert!(other.await.unwrap_err().is_cancelled());
    fixture.cleanup().await;
}

#[tokio::test]
async fn public_style_cleanup_removes_notification_function() {
    let fixture = Fixture::new(LongPollConfig::default()).await;
    let pruning_function = format!(
        "{}.prune_executions_batch(TEXT, BIGINT, BIGINT, INTEGER)",
        fixture.schema,
    );
    let pruning_exists: bool = sqlx::query_scalar("SELECT to_regprocedure($1) IS NOT NULL")
        .bind(&pruning_function)
        .fetch_one(&fixture.control)
        .await
        .unwrap();
    if !pruning_exists {
        sqlx::query(&format!(
            "CREATE FUNCTION {pruning_function} RETURNS VOID LANGUAGE plpgsql AS $$ BEGIN RETURN; END $$"
        )).execute(&fixture.control).await.unwrap();
    }
    sqlx::query(&format!("SELECT {}.cleanup_schema()", fixture.schema))
        .execute(&fixture.control)
        .await
        .unwrap();
    let exists: bool = sqlx::query_scalar("SELECT to_regprocedure($1) IS NOT NULL")
        .bind(format!("{}.duroxide_notify_queue_work()", fixture.schema))
        .fetch_one(&fixture.control)
        .await
        .unwrap();
    let pruning_exists: bool = sqlx::query_scalar("SELECT to_regprocedure($1) IS NOT NULL")
        .bind(&pruning_function)
        .fetch_one(&fixture.control)
        .await
        .unwrap();
    fixture.cleanup().await;
    assert!(!exists);
    assert!(
        !pruning_exists,
        "cleanup must retain migration 0028's batched-pruning DROP"
    );
}

#[tokio::test]
async fn notification_migration_preserves_an_application_function_with_the_old_generic_name() {
    let control = PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url())
        .await
        .unwrap();
    let schema = schema_name();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&control)
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE FUNCTION {schema}.notify_queue_work() RETURNS TRIGGER \
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'application-owned function'; END $$",
    ))
    .execute(&control)
    .await
    .unwrap();
    let fixture = Fixture::with_schema(polling_config(true), schema.clone()).await;
    Queue::Worker
        .enqueue(&fixture, "provider-owned-trigger", None)
        .await;
    let claimed = Queue::Worker
        .fetch(&fixture.provider, Duration::ZERO)
        .await
        .unwrap();
    Queue::Worker.ack(&fixture.provider, &claimed.token).await;
    sqlx::query(&format!("SELECT {schema}.cleanup_schema()"))
        .execute(&control)
        .await
        .unwrap();
    let definition: Option<String> =
        sqlx::query_scalar("SELECT prosrc FROM pg_proc WHERE oid = to_regprocedure($1)")
            .bind(format!("{schema}.notify_queue_work()"))
            .fetch_optional(&control)
            .await
            .unwrap();
    assert!(definition.is_some_and(|definition| definition.contains("application-owned function")));
    fixture.cleanup().await;
    control.close().await;
}

#[tokio::test]
async fn adv_blocked_timer_scans_do_not_accumulate_server_backends() {
    let mut config = polling_config(true);
    config.notifier_poll_interval = Duration::from_millis(500);
    let fixture = Fixture::new(config).await;
    let schema = fixture.schema.clone();
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url())
        .await
        .unwrap();
    let count_waiting = |admin: PgPool| {
        let schema = schema.clone();
        async move {
            // Other parallel tests deliberately hold unrelated database locks.
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' \
                 AND strpos(query, $1) > 0",
            )
            .bind(format!("FROM {schema}."))
            .fetch_one(&admin)
            .await
            .unwrap()
        }
    };
    let count_backends = |admin: PgPool| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND backend_type = 'client backend'",
        )
        .fetch_one(&admin)
        .await
        .unwrap()
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let backends_before = count_backends(admin.clone()).await;
    let mut locker = admin.begin().await.unwrap();
    sqlx::query(&format!(
        "LOCK TABLE {schema}.worker_queue IN ACCESS EXCLUSIVE MODE"
    ))
    .execute(&mut *locker)
    .await
    .unwrap();
    let mut waiting = Vec::new();
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        waiting.push(count_waiting(admin.clone()).await);
    }
    let backends_locked = count_backends(admin.clone()).await;
    locker.rollback().await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let waiting_after = count_waiting(admin.clone()).await;
    let backends_after = count_backends(admin.clone()).await;
    println!(
        "ADV-RESULT schema={schema} lock=ACCESS_EXCLUSIVE(worker_queue) held_s=8 notifier_poll_ms=500 lock_waiting_backends_each_second={waiting:?} database_client_backends_before={backends_before} at_8s={backends_locked} 2s_after_release={backends_after} lock_waiting_after_release={waiting_after}"
    );
    admin.close().await;
    fixture.cleanup().await;
    assert!(
        waiting.iter().all(|n| *n <= 2),
        "blocked timer scans must not accumulate waiting server backends: {waiting:?}"
    );
}

#[tokio::test]
async fn a_blocked_timer_refresh_does_not_block_notifications() {
    let mut config = polling_config(true);
    config.notifier_poll_interval = Duration::from_millis(50);
    let fixture = Fixture::new(config).await;
    let mut blocker = fixture.control.begin().await.unwrap();
    sqlx::query(&format!(
        "LOCK TABLE {}.orchestrator_queue IN ACCESS EXCLUSIVE MODE",
        fixture.schema,
    ))
    .execute(&mut *blocker)
    .await
    .unwrap();
    fixture.wait_for_blocked_refresh().await;
    let waiting = fixture.waiting_fetch(Queue::Worker).await;
    Queue::Worker
        .enqueue(&fixture, "refresh-blocked", None)
        .await;
    let claim = claimed(waiting).await;
    Queue::Worker.ack(&fixture.provider, &claim.token).await;
    blocker.rollback().await.unwrap();
    fixture.cleanup().await;
}

#[tokio::test]
async fn cancelling_a_blocked_refresh_does_not_strand_a_pool_connection() {
    for reconnect in [false, true] {
        let mut config = polling_config(true);
        config.notifier_poll_interval = Duration::from_millis(50);
        let fixture = Fixture::new(config).await;
        let mut blocker = fixture.control.begin().await.unwrap();
        sqlx::query(&format!(
            "LOCK TABLE {}.orchestrator_queue IN ACCESS EXCLUSIVE MODE",
            fixture.schema,
        ))
        .execute(&mut *blocker)
        .await
        .unwrap();
        fixture.wait_for_blocked_refresh().await;
        if reconnect {
            let pid = fixture.listener_pid().await.unwrap();
            sqlx::query("SELECT pg_terminate_backend($1)")
                .bind(pid)
                .execute(&fixture.control)
                .await
                .unwrap();
        }
        let Fixture {
            provider,
            control,
            schema,
        } = fixture;
        let pool = provider.pool().clone();
        let mut provider = Some(provider);
        if !reconnect {
            drop(provider.take());
        }
        // Let SQLx begin returning the cancelled query while the pool is still open.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let closed = tokio::time::timeout(Duration::from_secs(2), pool.close()).await;
        blocker.rollback().await.unwrap();
        drop(provider);
        pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&control)
            .await
            .unwrap();
        control.close().await;
        assert!(
            closed.is_ok(),
            "pool closure waited for a cancelled refresh's database lock; reconnect={reconnect}"
        );
    }
}

#[tokio::test]
async fn multiple_providers_receive_notifications_without_duplicate_claims() {
    let fixture = Fixture::enabled().await;
    let mut config = ProviderConfig::url(database_url());
    config.schema_name = Some(fixture.schema.clone());
    config.migration_policy = MigrationPolicy::VerifyOnly;
    config.long_poll.enabled = true;
    let second = Arc::new(PostgresProvider::new_with_config(config).await.unwrap());
    for queue in [Queue::Orchestration, Queue::Worker] {
        let first_waiter = fixture.waiting_fetch(queue).await;
        let second_waiter = {
            let provider = second.clone();
            tokio::spawn(async move { queue.fetch(&provider, POLL).await })
        };
        queue.enqueue(&fixture, "node-a", None).await;
        queue.enqueue(&fixture, "node-b", None).await;
        let a = claimed(first_waiter).await;
        let b = claimed(second_waiter).await;
        assert_ne!(a.token, b.token);
        assert_eq!((a.attempt, b.attempt), (1, 1));
        queue.ack(&fixture.provider, &a.token).await;
        queue.ack(&second, &b.token).await;
    }
    let pool = second.pool().clone();
    drop(second);
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn concurrent_schema_activation_is_idempotent() {
    let fixture = Fixture::new(LongPollConfig::default()).await;
    let mut config = ProviderConfig::url(database_url());
    config.schema_name = Some(fixture.schema.clone());
    config.long_poll.enabled = true;
    let (a, b) = tokio::join!(
        PostgresProvider::new_with_config(config.clone()),
        PostgresProvider::new_with_config(config),
    );
    for provider in [a.unwrap(), b.unwrap()] {
        let pool = provider.pool().clone();
        drop(provider);
        pool.close().await;
    }
    let mut config = ProviderConfig::url(database_url());
    config.schema_name = Some(fixture.schema.clone());
    config.long_poll.enabled = true;
    config.migration_policy = MigrationPolicy::VerifyOnly;
    let provider = PostgresProvider::new_with_config(config).await.unwrap();
    let pool = provider.pool().clone();
    drop(provider);
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn notification_installation_and_activation_follow_writer_lock_order() {
    let mut failures = Vec::new();
    for install in [false, true] {
        let fixture = Fixture::new(LongPollConfig::default()).await;
        let mut blocker = fixture.control.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout = '500ms'")
            .execute(&mut *blocker)
            .await
            .unwrap();
        sqlx::query(&format!(
            "LOCK TABLE {}.worker_queue IN ROW EXCLUSIVE MODE",
            fixture.schema,
        ))
        .execute(&mut *blocker)
        .await
        .unwrap();
        let application = format!("{}_activation", fixture.schema);
        let mut url = url::Url::parse(&database_url()).unwrap();
        url.query_pairs_mut()
            .append_pair("application_name", &application);
        let schema = fixture.schema.clone();
        let activation = async move {
            if install {
                let pool = PgPoolOptions::new()
                    .max_connections(1)
                    .connect(url.as_str())
                    .await
                    .unwrap();
                let mut tx = pool.begin().await.unwrap();
                sqlx::query(&format!("SET LOCAL search_path TO {schema}, pg_temp"))
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                sqlx::raw_sql(include_str!(
                    "../migrations/0030_add_long_poll_notifications.sql"
                ))
                .execute(&mut *tx)
                .await
                .unwrap();
                tx.commit().await.unwrap();
                pool.close().await;
            } else {
                let mut config = ProviderConfig::url(url.as_str());
                config.schema_name = Some(schema);
                config.long_poll.enabled = true;
                let provider = PostgresProvider::new_with_config(config).await.unwrap();
                let pool = provider.pool().clone();
                drop(provider);
                pool.close().await;
            }
        };
        let writer = async {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity a \
                     JOIN pg_locks l ON l.pid = a.pid \
                     WHERE a.application_name = $1 AND a.wait_event_type = 'Lock' \
                     AND NOT l.granted AND l.relation = $2::TEXT::REGCLASS)",
                )
                .bind(&application)
                .bind(format!("{}.worker_queue", fixture.schema))
                .fetch_one(&fixture.control)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "activation did not reach the worker lock"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let writer_lock = sqlx::query(&format!(
                "LOCK TABLE {}.orchestrator_queue IN ROW EXCLUSIVE MODE",
                fixture.schema,
            ))
            .execute(&mut *blocker)
            .await;
            blocker.rollback().await.unwrap();
            writer_lock
        };
        let ((), writer_lock) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(activation, writer)
        })
        .await
        .unwrap();
        fixture.cleanup().await;
        if let Err(error) = writer_lock {
            failures.push((install, error.to_string()));
        }
    }
    assert!(
        failures.is_empty(),
        "installation/activation must not hold the orchestration queue while waiting for a writer's worker lock: {failures:?}",
    );
}

#[tokio::test]
async fn activation_releases_worker_lock_before_retrying_reverse_order_contention() {
    let fixture = Fixture::new(LongPollConfig::default()).await;
    let mut blocker = fixture.control.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '500ms'")
        .execute(&mut *blocker)
        .await
        .unwrap();
    sqlx::query(&format!(
        "LOCK TABLE {}.orchestrator_queue IN ROW EXCLUSIVE MODE",
        fixture.schema,
    ))
    .execute(&mut *blocker)
    .await
    .unwrap();
    let application = format!("{}_retry", fixture.schema);
    let mut url = url::Url::parse(&database_url()).unwrap();
    url.query_pairs_mut()
        .append_pair("application_name", &application);
    let mut config = ProviderConfig::url(url.as_str());
    config.schema_name = Some(fixture.schema.clone());
    config.long_poll.enabled = true;
    let activation = tokio::spawn(PostgresProvider::new_with_config(config));
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let tried_second_lock: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE application_name = $1 \
             AND strpos(query, 'orchestrator_queue IN SHARE ROW EXCLUSIVE MODE') > 0)",
        )
        .bind(&application)
        .fetch_one(&fixture.control)
        .await
        .unwrap();
        if tried_second_lock {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "activation did not try the contended lock"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let writer_lock = sqlx::query(&format!(
        "LOCK TABLE {}.worker_queue IN ROW EXCLUSIVE MODE",
        fixture.schema,
    ))
    .execute(&mut *blocker)
    .await;
    blocker.rollback().await.unwrap();
    let provider = tokio::time::timeout(Duration::from_secs(5), activation)
        .await
        .unwrap()
        .unwrap()
        .expect("activation should retry after the blocker exits");
    let pool = provider.pool().clone();
    drop(provider);
    pool.close().await;
    fixture.cleanup().await;
    writer_lock.expect("activation must release the worker lock before retrying");
}

#[tokio::test]
async fn runtime_executes_activities_and_timer_then_shuts_down() {
    use duroxide::runtime::{registry::ActivityRegistry, Runtime};
    use duroxide::{ActivityContext, Client, OrchestrationContext, OrchestrationRegistry};

    let fixture = Fixture::enabled().await;
    let activities = ActivityRegistry::builder()
        .register("Echo", |_ctx: ActivityContext, input: String| async move {
            Ok(input)
        })
        .build();
    let orchestrations = OrchestrationRegistry::builder()
        .register(
            "Sequence",
            |ctx: OrchestrationContext, input: String| async move {
                let value = ctx.schedule_activity("Echo", input).await?;
                ctx.schedule_timer(Duration::from_millis(200)).await;
                ctx.schedule_activity_on_session("Echo", value, "session")
                    .await
            },
        )
        .build();
    let runtime =
        Runtime::start_with_store(fixture.provider.clone(), activities, orchestrations).await;
    let client = Client::new(fixture.provider.clone());
    client
        .start_orchestration("runtime-test", "Sequence", "result")
        .await
        .unwrap();
    let status = client
        .wait_for_orchestration("runtime-test", Duration::from_secs(10))
        .await
        .unwrap();
    assert!(
        matches!(status, duroxide::OrchestrationStatus::Completed { output, .. } if output == "result")
    );
    tokio::time::timeout(Duration::from_secs(3), runtime.shutdown(Some(1000)))
        .await
        .expect("shutdown must cancel waiting dispatchers");
    drop(client);
    fixture.cleanup().await;
}

#[tokio::test]
async fn upgrading_pre_notification_schema_preserves_work_and_defaults_to_disabled() {
    let control = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url())
        .await
        .unwrap();
    let schema = schema_name();
    harness::migrate_through(&control, &schema, 29).await;
    let payload = serde_json::to_string(&activity("retained", None, None)).unwrap();
    sqlx::query(&format!(
        "INSERT INTO {schema}.worker_queue \
         (work_item, visible_at, created_at, instance_id, execution_id, activity_id) \
         VALUES ($1, now(), now(), 'retained', 1, 1)",
    ))
    .bind(&payload)
    .execute(&control)
    .await
    .unwrap();
    let provider = PostgresProvider::new_with_schema(&database_url(), Some(&schema))
        .await
        .unwrap();
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_trigger WHERE tgrelid = $1::TEXT::REGCLASS \
         AND NOT tgisinternal AND tgenabled <> 'D'",
    )
    .bind(format!("{schema}.worker_queue"))
    .fetch_one(&control)
    .await
    .unwrap();
    assert_eq!(active, 0);
    let retained: String =
        sqlx::query_scalar(&format!("SELECT work_item FROM {schema}.worker_queue"))
            .fetch_one(&control)
            .await
            .unwrap();
    assert_eq!(retained, payload);
    let fetched = provider
        .fetch_work_item(LOCK, Duration::ZERO, None, &TagFilter::Any)
        .await
        .unwrap();
    assert!(fetched.is_some());
    provider.cleanup_schema().await.unwrap();
    let pool = provider.pool().clone();
    drop(provider);
    pool.close().await;
    control.close().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL max_prepared_transactions >= 1"]
async fn two_phase_commit_is_preserved_until_explicit_notification_activation() {
    let fixture = Fixture::new(LongPollConfig::default()).await;
    let setting: String = sqlx::query_scalar("SHOW max_prepared_transactions")
        .fetch_one(&fixture.control)
        .await
        .unwrap();
    assert!(
        setting.parse::<u32>().unwrap() > 0,
        "enable max_prepared_transactions for this test"
    );
    let mut connection = fixture.control.acquire().await.unwrap();
    for enabled in [false, true] {
        if enabled {
            let mut config = ProviderConfig::url(database_url());
            config.schema_name = Some(fixture.schema.clone());
            config.long_poll.enabled = true;
            let provider = PostgresProvider::new_with_config(config).await.unwrap();
            let pool = provider.pool().clone();
            drop(provider);
            pool.close().await;
        }
        sqlx::query("BEGIN")
            .execute(&mut *connection)
            .await
            .unwrap();
        sqlx::query(&format!(
            "INSERT INTO {}.worker_queue(work_item, visible_at, created_at) VALUES ($1, now(), now())",
            fixture.schema,
        ))
        .bind(serde_json::to_string(&activity("prepared", None, None)).unwrap())
        .execute(&mut *connection).await.unwrap();
        let prepared = sqlx::query(&format!("PREPARE TRANSACTION '{}'", fixture.schema))
            .execute(&mut *connection)
            .await;
        if enabled {
            assert!(prepared.unwrap_err().to_string().contains("NOTIFY"));
            sqlx::query("ROLLBACK")
                .execute(&mut *connection)
                .await
                .unwrap();
        } else {
            prepared.expect("short-polling-only schemas must still support two-phase commit");
            sqlx::query(&format!("ROLLBACK PREPARED '{}'", fixture.schema))
                .execute(&mut *connection)
                .await
                .unwrap();
        }
    }
    drop(connection);
    fixture.cleanup().await;
}

const COMMIT_WAIT_SAMPLE_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Default, serde::Serialize)]
struct CommitWaits {
    samples: u64,
    elapsed_seconds: f64,
    notification_lock_backend_seconds: f64,
    synchronous_replication_backend_seconds: f64,
    max_notification_waiters: i64,
    max_synchronous_replication_waiters: i64,
}

async fn start_commit_wait_sampling(
    fixture: &Fixture,
) -> (tokio::sync::oneshot::Sender<()>, JoinHandle<CommitWaits>) {
    let application: String = sqlx::query_scalar("SELECT current_setting('application_name')")
        .fetch_one(fixture.provider.pool())
        .await
        .unwrap();
    let control = fixture.control.clone();
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let start = Instant::now();
        let mut previous = start;
        let mut totals = CommitWaits::default();
        let mut ticks = tokio::time::interval(COMMIT_WAIT_SAMPLE_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = &mut stopped => break,
                _ = ticks.tick() => {
                    // PreCommit_Notify serializes commits on the shared pg_database/0
                    // heavyweight object lock, not the short-lived NotifyQueue LWLock.
                    let (notify, replication): (i64, i64) = sqlx::query_as(
                        "WITH notification_waiters AS MATERIALIZED (
                             SELECT DISTINCT l.pid FROM pg_locks l
                             WHERE NOT l.granted AND l.locktype = 'object'
                               AND l.classid = 'pg_catalog.pg_database'::regclass
                               AND l.objid = 0 AND l.objsubid = 0 AND l.mode = 'AccessExclusiveLock')
                         SELECT count(*) FILTER (WHERE n.pid IS NOT NULL),
                         count(*) FILTER (WHERE a.wait_event = 'SyncRep')
                         FROM pg_stat_activity a
                         LEFT JOIN notification_waiters n ON n.pid = a.pid
                         WHERE a.datname = current_database() AND a.application_name = $1
                           AND a.backend_type = 'client backend'",
                    ).bind(&application).fetch_one(&control).await.unwrap();
                    let now = Instant::now();
                    let elapsed = now.duration_since(previous).as_secs_f64();
                    totals.samples += 1;
                    totals.notification_lock_backend_seconds += notify as f64 * elapsed;
                    totals.synchronous_replication_backend_seconds += replication as f64 * elapsed;
                    totals.max_notification_waiters = totals.max_notification_waiters.max(notify);
                    totals.max_synchronous_replication_waiters =
                        totals.max_synchronous_replication_waiters.max(replication);
                    previous = now;
                }
            }
        }
        totals.elapsed_seconds = start.elapsed().as_secs_f64();
        totals
    });
    (stop, task)
}

async fn benchmark_renewals(
    fixture: &Fixture,
    clients: usize,
    duration: Duration,
    enabled: bool,
    repetition: usize,
) {
    let lease = Duration::from_secs(60);
    let mut claims = Vec::new();
    for lane in 0..clients {
        let owner = format!("bench-renew-{lane}");
        Queue::Orchestration.enqueue(fixture, &owner, None).await;
        let (item, orch_token, _) = fixture
            .provider
            .fetch_orchestration_item(lease, Duration::ZERO, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.instance, owner);
        fixture
            .provider
            .enqueue_for_worker(activity(&owner, Some(&owner), None))
            .await
            .unwrap();
        let (item, worker_token, _) = fixture
            .provider
            .fetch_work_item(
                lease,
                Duration::ZERO,
                Some(&SessionFetchConfig {
                    owner_id: owner.clone(),
                    lock_timeout: lease,
                }),
                &TagFilter::Any,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(item, WorkItem::ActivityExecute { instance, .. } if instance == owner));
        claims.push((owner, orch_token, worker_token));
    }
    let (stop_sampling, samples) = start_commit_wait_sampling(fixture).await;
    let start = Instant::now();
    let deadline = start + duration;
    let mut tasks = tokio::task::JoinSet::new();
    for (owner, orch, worker) in claims {
        let provider = fixture.provider.clone();
        tasks.spawn(async move {
            let mut renewals = 0_u64;
            while Instant::now() < deadline {
                provider
                    .renew_orchestration_item_lock(&orch, lease)
                    .await
                    .unwrap();
                provider.renew_work_item_lock(&worker, lease).await.unwrap();
                assert_eq!(
                    provider
                        .renew_session_lock(&[owner.as_str()], lease, lease)
                        .await
                        .unwrap(),
                    1,
                );
                renewals += 3;
            }
            renewals
        });
    }
    let mut renewals = 0;
    while let Some(result) = tasks.join_next().await {
        renewals += result.unwrap();
    }
    let elapsed = start.elapsed().as_secs_f64();
    stop_sampling
        .send(())
        .expect("commit-wait sampler must remain active");
    let waits = samples.await.unwrap();
    assert!(renewals > 0);
    if enabled {
        assert!(
            waits.max_notification_waiters > 0,
            "renewal contention must be observed"
        );
    } else {
        assert_eq!(waits.notification_lock_backend_seconds, 0.0);
    }
    println!(
        "BENCH {}",
        serde_json::json!({
            "phase": "renewals", "long_poll": enabled, "clients": clients, "repetition": repetition,
            "lease_seconds": lease.as_secs(), "renewals": renewals, "elapsed_seconds": elapsed,
            "renewals_per_second": renewals as f64 / elapsed,
            "sample_interval_ms": COMMIT_WAIT_SAMPLE_INTERVAL.as_millis(),
            "commit_waits": waits,
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local release-mode benchmark; requires PostgreSQL without assertions"]
async fn workflow_latency_and_throughput_with_long_polling() {
    benchmark_workflows(2, 20, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a synchronous standby and DUROXIDE_PG_POOL_MAX >= 98; run in release mode"]
async fn notification_contention_with_synchronous_standby() {
    benchmark_workflows(16, 64, true).await;
}

async fn benchmark_workflows(concurrency: usize, clients: usize, require_standby: bool) {
    use duroxide::runtime::{registry::ActivityRegistry, Runtime, RuntimeOptions};
    use duroxide::{
        ActivityContext, Client, OrchestrationContext, OrchestrationRegistry, OrchestrationStatus,
    };

    const REPETITIONS: usize = 3;
    const DURATION: Duration = Duration::from_secs(10);
    const SPARSE_SAMPLES: usize = 20;
    const SPARSE_GAP: Duration = Duration::from_millis(200);

    async fn complete(client: &Client, instance: &str, activities: usize) -> Duration {
        let start = Instant::now();
        let input = activities.to_string();
        client
            .start_orchestration(instance, "Bench", &input)
            .await
            .unwrap();
        let status = client
            .wait_for_orchestration(instance, Duration::from_secs(30))
            .await
            .unwrap();
        assert!(
            matches!(&status, OrchestrationStatus::Completed { output, .. } if output == &input),
            "unexpected benchmark outcome: {status:?}"
        );
        start.elapsed()
    }

    for enabled in [false, true] {
        for activities_per_workflow in [1, 5] {
            let mut throughputs = Vec::new();
            for repetition in 0..REPETITIONS {
                let fixture = Fixture::new(polling_config(enabled)).await;
                let can_read_stats: bool = sqlx::query_scalar(
                    "SELECT pg_has_role(current_user, 'pg_read_all_stats', 'USAGE')",
                )
                .fetch_one(&fixture.control)
                .await
                .expect("check benchmark statistics privileges");
                assert!(
                    can_read_stats,
                    "the benchmark role requires pg_read_all_stats (or superuser) to read replication and wait statistics"
                );
                let settings: serde_json::Value = sqlx::query_scalar(
                    "SELECT jsonb_build_object(
                        'postgres_version', current_setting('server_version'),
                        'debug_assertions', current_setting('debug_assertions'),
                        'fsync', current_setting('fsync'),
                        'full_page_writes', current_setting('full_page_writes'),
                        'synchronous_commit', current_setting('synchronous_commit'),
                        'synchronous_standby_names', current_setting('synchronous_standby_names'),
                        'replicas', (SELECT COALESCE(jsonb_agg(jsonb_build_object(
                            'application_name', application_name, 'state', state, 'sync_state', sync_state)
                            ORDER BY application_name), '[]'::jsonb) FROM pg_stat_replication))",
                )
                .fetch_one(&fixture.control)
                .await
                .unwrap();
                assert_eq!(settings["debug_assertions"], "off");
                if require_standby {
                    assert_eq!(settings["fsync"], "on");
                    assert_eq!(settings["full_page_writes"], "on");
                    assert!(matches!(
                        settings["synchronous_commit"].as_str(),
                        Some("on" | "remote_apply")
                    ));
                    assert!(
                        settings["replicas"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|replica| replica["state"] == "streaming"
                                && matches!(
                                    replica["sync_state"].as_str(),
                                    Some("sync" | "quorum")
                                )),
                        "this profile requires an active synchronous standby: {settings}"
                    );
                    assert!(
                        fixture.provider.pool().options().get_max_connections() as usize
                            >= clients + 2 * concurrency + 2,
                        "provide enough connections to measure server locks rather than pool queueing",
                    );
                    let mut warm = Vec::new();
                    for _ in 0..clients + 2 * concurrency + 1 {
                        warm.push(fixture.provider.pool().acquire().await.unwrap());
                    }
                    drop(warm);
                }
                let activities = ActivityRegistry::builder()
                    .register("Echo", |_ctx: ActivityContext, input: String| async move {
                        Ok(input)
                    })
                    .build();
                let orchestrations = OrchestrationRegistry::builder()
                    .register(
                        "Bench",
                        |ctx: OrchestrationContext, input: String| async move {
                            let count =
                                input.parse::<usize>().map_err(|error| error.to_string())?;
                            for _ in 0..count {
                                ctx.schedule_activity("Echo", input.clone()).await?;
                            }
                            Ok(input)
                        },
                    )
                    .build();
                let options = RuntimeOptions {
                    orchestration_concurrency: concurrency,
                    worker_concurrency: concurrency,
                    dispatcher_min_poll_interval: Duration::from_millis(100),
                    dispatcher_long_poll_timeout: Duration::from_secs(30),
                    ..Default::default()
                };
                println!(
                    "BENCH {}",
                    serde_json::json!({
                        "phase": "config", "long_poll": enabled, "repetition": repetition,
                        "rust_debug_assertions": cfg!(debug_assertions),
                        "activities_per_workflow": activities_per_workflow,
                        "orch_concurrency": options.orchestration_concurrency,
                        "worker_concurrency": options.worker_concurrency,
                        "pool_max": fixture.provider.pool().options().get_max_connections(),
                        "clients": clients, "duration_seconds": DURATION.as_secs(),
                        "postgres": settings,
                    })
                );
                let runtime = Runtime::start_with_options(
                    fixture.provider.clone(),
                    activities,
                    orchestrations,
                    options,
                )
                .await;
                let client = Arc::new(Client::new(fixture.provider.clone()));
                complete(&client, "warmup", activities_per_workflow).await;
                if activities_per_workflow == 1 && repetition == 0 {
                    let mut latencies = Vec::new();
                    for sample in 0..SPARSE_SAMPLES {
                        tokio::time::sleep(SPARSE_GAP).await;
                        latencies.push(complete(&client, &format!("sparse-{sample}"), 1).await);
                    }
                    latencies.sort_unstable();
                    let median_ms = (latencies[SPARSE_SAMPLES / 2 - 1].as_secs_f64()
                        + latencies[SPARSE_SAMPLES / 2].as_secs_f64())
                        * 500.0;
                    println!(
                        "BENCH {}",
                        serde_json::json!({
                            "phase": "sparse", "long_poll": enabled, "samples": SPARSE_SAMPLES,
                            "idle_gap_ms": SPARSE_GAP.as_millis(), "median_ms": median_ms,
                        })
                    );
                }
                let (stop_sampling, samples) = start_commit_wait_sampling(&fixture).await;
                let start = Instant::now();
                let deadline = start + DURATION;
                let mut tasks = tokio::task::JoinSet::new();
                for lane in 0..clients {
                    let client = client.clone();
                    tasks.spawn(async move {
                        let mut completed = 0;
                        while Instant::now() < deadline {
                            complete(
                                &client,
                                &format!("loaded-{lane}-{completed}"),
                                activities_per_workflow,
                            )
                            .await;
                            completed += 1;
                        }
                        completed
                    });
                }
                let mut completed = 0;
                while let Some(result) = tasks.join_next().await {
                    completed += result.unwrap();
                }
                let elapsed = start.elapsed().as_secs_f64();
                stop_sampling
                    .send(())
                    .expect("commit-wait sampler must remain active");
                let waits = samples.await.unwrap();
                if require_standby && enabled {
                    assert!(
                        waits.max_notification_waiters > 0,
                        "notification contention must be observed"
                    );
                    assert!(
                        waits.max_synchronous_replication_waiters > 0,
                        "synchronous commit waits must be observed"
                    );
                }
                if !enabled {
                    assert_eq!(waits.notification_lock_backend_seconds, 0.0);
                }
                assert!(completed > 0);
                let throughput = completed as f64 / elapsed;
                throughputs.push(throughput);
                println!(
                    "BENCH {}",
                    serde_json::json!({
                        "phase": "loaded", "long_poll": enabled, "repetition": repetition,
                        "activities_per_workflow": activities_per_workflow,
                        "completed": completed, "elapsed_seconds": elapsed,
                        "workflows_per_second": throughput,
                        "sample_interval_ms": COMMIT_WAIT_SAMPLE_INTERVAL.as_millis(),
                        "commit_waits": waits,
                    })
                );
                runtime.shutdown(Some(1000)).await;
                drop(client);
                if require_standby && activities_per_workflow == 1 {
                    benchmark_renewals(&fixture, clients, DURATION, enabled, repetition).await;
                }
                fixture.cleanup().await;
            }
            throughputs.sort_by(f64::total_cmp);
            println!(
                "BENCH {}",
                serde_json::json!({
                    "phase": "loaded_median", "long_poll": enabled,
                    "activities_per_workflow": activities_per_workflow,
                    "workflows_per_second": throughputs[REPETITIONS / 2],
                })
            );
        }
    }
}

#[tokio::test]
#[ignore = "slow local benchmark; requires pg_stat_statements and PostgreSQL without assertions"]
async fn idle_query_load_is_reduced_with_long_polling() {
    use duroxide::runtime::{registry::ActivityRegistry, Runtime};
    use duroxide::OrchestrationRegistry;

    let mut calls = Vec::new();
    for enabled in [false, true] {
        let fixture = Fixture::new(polling_config(enabled)).await;
        let assertions: String = sqlx::query_scalar("SHOW debug_assertions")
            .fetch_one(&fixture.control)
            .await
            .unwrap();
        assert_eq!(
            assertions, "off",
            "use a non-assert PostgreSQL build for benchmarks"
        );
        let statement_count = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(SUM(calls), 0)::BIGINT FROM pg_stat_statements \
                 WHERE toplevel AND dbid = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                   AND strpos(query, 'pg_stat_statements') = 0",
            )
            .fetch_one(&fixture.control)
            .await
            .expect("create pg_stat_statements in the benchmark database")
        };
        let runtime = Runtime::start_with_store(
            fixture.provider.clone(),
            ActivityRegistry::builder().build(),
            OrchestrationRegistry::builder().build(),
        )
        .await;
        let before = statement_count().await;
        let start = Instant::now();
        tokio::time::sleep(Duration::from_secs(65)).await;
        let elapsed = start.elapsed().as_secs_f64();
        let count = statement_count().await - before;
        println!(
            "long_poll={enabled}: {count} provider SQL calls in {elapsed:.3}s ({:.3}/s)",
            count as f64 / elapsed,
        );
        calls.push(count);
        runtime.shutdown(Some(1000)).await;
        fixture.cleanup().await;
    }
    assert!(calls[0] > 0);
    assert!(
        calls[1] < calls[0] / 20,
        "idle query counts: short={}, long={}",
        calls[0],
        calls[1]
    );
}
