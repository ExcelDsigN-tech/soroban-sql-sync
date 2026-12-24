use crate::{
    api::errors::ApiError,
    ingest::ListenerStatus,
    metrics::METRICS,
    storage::{ContractEvent, EventFilters, EventRepository, QueryPhaseTracker, QueryTimeoutError},
    types::HealthResponse,
};
use anyhow::Result;
use async_trait::async_trait;
use axum::{
    body::Body,
    extract::{rejection::QueryRejection, MatchedPath, Path, Query, State},
    http::{header, HeaderName, HeaderValue, Method, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::{
    any::Any,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tower_http::{
    catch_panic::CatchPanicLayer,
    cors::{AllowOrigin, CorsLayer},
};
use tracing::Instrument;

/// How long `/health` waits for the database before reporting it unavailable.
const HEALTH_DB_TIMEOUT: Duration = Duration::from_secs(2);

/// Ingestion is stalled when no checkpoint was saved for this long. An idle
/// listener saves one every 5 seconds; one retrying a failing RPC waits up to
/// 30 seconds between attempts.
const STALLED_AFTER: Duration = Duration::from_secs(60);

static CORRELATION_COUNTER: AtomicU64 = AtomicU64::new(1);

#[async_trait]
pub trait EventStore: Send + Sync {
    /// Checks that the store answers.
    async fn ping(&self) -> Result<()>;

    /// Time since the listener last saved its checkpoint, if it ever did.
    async fn checkpoint_age(&self) -> Result<Option<Duration>>;

    async fn latest_ledger(&self) -> Result<Option<i64>>;

    /// Total number of matching events and one page of them, read from the
    /// same snapshot so the two always agree, bounded by `timeout`. When
    /// `phase` is provided, the store records whether the `count` or `page`
    /// sub-query is in flight.
    async fn events_page_by_contract(
        &self,
        contract_id: &str,
        filters: &EventFilters,
        timeout: Duration,
        phase: Option<&QueryPhaseTracker>,
    ) -> Result<(i64, Vec<ContractEvent>)>;
}

#[async_trait]
impl EventStore for EventRepository {
    async fn ping(&self) -> Result<()> {
        EventRepository::ping(self).await
    }

    async fn checkpoint_age(&self) -> Result<Option<Duration>> {
        EventRepository::checkpoint_age(self).await
    }

    async fn latest_ledger(&self) -> Result<Option<i64>> {
        self.get_latest_ledger().await
    }

    async fn events_page_by_contract(
        &self,
        contract_id: &str,
        filters: &EventFilters,
        timeout: Duration,
        phase: Option<&QueryPhaseTracker>,
    ) -> Result<(i64, Vec<ContractEvent>)> {
        self.events_page_by_contract_filtered_with_timeout(
            contract_id,
            filters,
            Some(timeout),
            phase,
        )
        .await
    }
}

#[derive(Clone)]
pub struct ApiState {
    store: Arc<dyn EventStore>,
    listener: ListenerStatus,
    /// How long one `/events` request may wait for the database in total.
    events_query_timeout: Duration,
}

impl ApiState {
    pub fn new(
        store: Arc<dyn EventStore>,
        listener: ListenerStatus,
        events_query_timeout: Duration,
    ) -> Self {
        Self {
            store,
            listener,
            events_query_timeout,
        }
    }
}

pub fn create_router(
    pool: PgPool,
    listener: ListenerStatus,
    cors_origins: &[HeaderValue],
    events_query_timeout: Duration,
) -> Router {
    create_router_with_store(
        Arc::new(EventRepository::new(pool)),
        listener,
        cors_origins,
        events_query_timeout,
    )
}

pub fn create_router_with_store(
    store: Arc<dyn EventStore>,
    listener: ListenerStatus,
    cors_origins: &[HeaderValue],
    events_query_timeout: Duration,
) -> Router {
    let router = Router::new()
        .route("/health", get(health))
        .route("/events/{contract_id}", get(events_by_contract))
        .route("/metrics", get(metrics))
        // Only runs for matched routes, where the route pattern is known; that keeps the
        // `route` label to a handful of values however many contract ids are requested.
        .route_layer(middleware::from_fn(http_metrics_middleware))
        .fallback(not_found)
        // Inside the correlation-id layer, so a 500 from a panic is logged and
        // carries the header like any other response.
        .layer(CatchPanicLayer::custom(panic_response))
        .layer(middleware::from_fn(correlation_id_middleware))
        .with_state(ApiState::new(store, listener, events_query_timeout));

    // Outermost, so error responses are readable by the browser client too.
    if cors_origins.is_empty() {
        router
    } else {
        router.layer(cors_layer(cors_origins))
    }
}

/// Lets browser clients on `origins` read the API. The API is read-only, so
/// only GET is allowed. Clients may send and read the correlation id.
fn cors_layer(origins: &[HeaderValue]) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins.iter().cloned()))
        .allow_methods([Method::GET])
        .allow_headers([correlation_header()])
        .expose_headers([correlation_header()])
}

#[derive(Debug, Deserialize)]
struct EventQuery {
    from_ledger: Option<i64>,
    to_ledger: Option<i64>,
    event_type: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
}

#[derive(Debug, Serialize)]
struct EventListResponse {
    contract_id: String,
    /// Total number of matching events across all pages under the active query filters.
    total: i64,
    page: i64,
    page_size: i64,
    events: Vec<ContractEvent>,
}

/// Prometheus text exposition of the listener, decoder and HTTP metrics.
async fn metrics() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        METRICS.render(),
    )
}

async fn not_found() -> ApiError {
    ApiError::NotFound("route not found".to_string())
}

async fn http_metrics_middleware(request: Request<Body>, next: Next) -> Response {
    let method = request.method().to_string();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".to_string(), |path| path.as_str().to_string());
    let started = Instant::now();
    let response = next.run(request).await;
    METRICS.observe_request(
        &method,
        &route,
        response.status().as_u16(),
        started.elapsed(),
    );
    response
}

/// The last successful ingestion checkpoint, inferred from its database age.
/// A ledger number is not a timestamp and is not used here.
fn last_refreshed_at(checkpoint_age: Option<Duration>) -> Option<String> {
    checkpoint_age.map(|age| {
        (OffsetDateTime::now_utc() - age)
            .format(&Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
    })
}

/// Reports the real state of the database and the listener. Only an unreachable
/// database is a 503: without the listener, stored events are still served.
async fn health(State(state): State<ApiState>) -> (StatusCode, Json<HealthResponse>) {
    let running_for = state.listener.running_for();
    let checks = async {
        state.store.ping().await?;
        let latest_ledger = state.store.latest_ledger().await?;
        anyhow::Ok((latest_ledger, state.store.checkpoint_age().await?))
    };

    let error = match tokio::time::timeout(HEALTH_DB_TIMEOUT, checks).await {
        Ok(Ok((latest_ledger, checkpoint_age))) => {
            let ingestion = ingestion_state(running_for, checkpoint_age);
            let status = if ingestion == "running" {
                "ok"
            } else {
                "degraded"
            };
            return (
                StatusCode::OK,
                Json(HealthResponse {
                    status: status.to_string(),
                    database: "connected".to_string(),
                    ingestion: ingestion.to_string(),
                    latest_ledger: latest_ledger.and_then(|ledger| u64::try_from(ledger).ok()),
                    last_refreshed_at: last_refreshed_at(checkpoint_age),
                }),
            );
        }
        Ok(Err(error)) => error,
        // #231: a timeout or transient ping failure is not an unreachable
        // database. Stored events are still served, so report degraded 200.
        Err(_) => {
            return (
                StatusCode::OK,
                Json(HealthResponse {
                    status: "degraded".to_string(),
                    database: "slow".to_string(),
                    ingestion: ingestion_state(running_for, None).to_string(),
                    latest_ledger: None,
                    last_refreshed_at: None,
                }),
            )
        }
    };

    tracing::error!("health check: database unavailable: {error:#}");
    // The listener cannot store anything without the database.
    let ingestion = running_for.map_or("stopped", |_| "stalled");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(HealthResponse {
            status: "unavailable".to_string(),
            database: "unavailable".to_string(),
            ingestion: ingestion.to_string(),
            latest_ledger: None,
            last_refreshed_at: None,
        }),
    )
}

/// `stopped` when the listener is not running in this process, `stalled` when
/// it has not saved a checkpoint for [`STALLED_AFTER`], otherwise `running`. A
/// listener that just started gets the same time to save its first checkpoint.
fn ingestion_state(
    running_for: Option<Duration>,
    checkpoint_age: Option<Duration>,
) -> &'static str {
    match running_for {
        None => "stopped",
        Some(uptime) if uptime.min(checkpoint_age.unwrap_or(uptime)) <= STALLED_AFTER => "running",
        Some(_) => "stalled",
    }
}

async fn events_by_contract(
    State(state): State<ApiState>,
    Path(contract_id): Path<String>,
    query: Result<Query<EventQuery>, QueryRejection>,
) -> Result<Json<EventListResponse>, ApiError> {
    // Map a malformed query string (such as `page=abc`) to the JSON error shape
    // instead of axum's plain-text rejection.
    let Query(query) = query.map_err(|rejection| {
        ApiError::BadRequest(format!(
            "invalid query parameter: {}",
            rejection.body_text()
        ))
    })?;
    let contract_id = contract_id.trim();
    if contract_id.is_empty() {
        return Err(ApiError::BadRequest(
            "contract_id path parameter must not be empty".to_string(),
        ));
    }

    let (filters, page, page_size) = query.into_filters()?;
    // One deadline for the combined snapshot, enforced both in PostgreSQL
    // (`statement_timeout`) and on the Rust future so a timed-out request
    // cancels database work as well as the client response. Track which
    // sub-query was running so a timeout can point the client at the right
    // thing to narrow.
    let phase = QueryPhaseTracker::default();
    let result = tokio::time::timeout(
        state.events_query_timeout,
        state.store.events_page_by_contract(
            contract_id,
            &filters,
            state.events_query_timeout,
            Some(&phase),
        ),
    )
    .await
    .map_err(|_| ApiError::TimeoutInPhase(state.events_query_timeout, phase.current().as_str()))?;

    let (total, events) = match result {
        Ok(page) => page,
        Err(err) if err.downcast_ref::<QueryTimeoutError>().is_some() => {
            return Err(ApiError::TimeoutInPhase(
                state.events_query_timeout,
                phase.current().as_str(),
            ));
        }
        Err(err) => return Err(ApiError::Internal(err)),
    };

    Ok(Json(EventListResponse {
        contract_id: contract_id.to_string(),
        total,
        page,
        page_size,
        events,
    }))
}

impl EventQuery {
    fn into_filters(self) -> Result<(EventFilters, i64, i64), ApiError> {
        let page = self.page.unwrap_or(1);
        let page_size = self.page_size.unwrap_or(50);

        if page < 1 {
            return Err(ApiError::BadRequest(
                "page must be greater than or equal to 1".to_string(),
            ));
        }

        if !(1..=500).contains(&page_size) {
            return Err(ApiError::BadRequest(
                "page_size must be between 1 and 500".to_string(),
            ));
        }

        if let (Some(from_ledger), Some(to_ledger)) = (self.from_ledger, self.to_ledger) {
            if from_ledger > to_ledger {
                return Err(ApiError::BadRequest(
                    "from_ledger must be less than or equal to to_ledger".to_string(),
                ));
            }
        }

        if self.from_ledger.is_some_and(|ledger| ledger < 0)
            || self.to_ledger.is_some_and(|ledger| ledger < 0)
        {
            return Err(ApiError::BadRequest(
                "ledger filters must be non-negative".to_string(),
            ));
        }

        let offset = (page - 1).checked_mul(page_size).ok_or_else(|| {
            ApiError::BadRequest("page and page_size produce an invalid offset".to_string())
        })?;

        let event_type = self
            .event_type
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        Ok((
            EventFilters {
                from_ledger: self.from_ledger,
                to_ledger: self.to_ledger,
                event_type,
                limit: page_size,
                offset,
            },
            page,
            page_size,
        ))
    }
}

/// Turns a panic in a handler into the usual JSON 500. The message is logged,
/// not sent to the client.
fn panic_response(panic: Box<dyn Any + Send + 'static>) -> Response {
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("unknown panic");
    ApiError::Internal(anyhow::anyhow!("request handler panicked: {message}")).into_response()
}

async fn correlation_id_middleware(mut request: Request<Body>, next: Next) -> Response {
    let header_name = correlation_header();
    let correlation_id = request
        .headers()
        .get(&header_name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| is_valid_correlation_id(value))
        .map(ToOwned::to_owned)
        .unwrap_or_else(next_correlation_id);

    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let span = tracing::info_span!(
        "api_request",
        correlation_id = %correlation_id,
        method = %method,
        path = %path
    );

    request.extensions_mut().insert(correlation_id.clone());
    let mut response = next.run(request).instrument(span).await;

    if let Ok(value) = HeaderValue::from_str(&correlation_id) {
        response.headers_mut().insert(header_name, value);
    }

    tracing::info!(
        correlation_id = %correlation_id,
        method = %method,
        path = %path,
        status = response.status().as_u16(),
        "handled API request"
    );

    response
}

fn correlation_header() -> HeaderName {
    HeaderName::from_static("x-correlation-id")
}

fn is_valid_correlation_id(value: &str) -> bool {
    let len = value.len();
    (1..=128).contains(&len)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn next_correlation_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_micros())
        .unwrap_or_default();
    let counter = CORRELATION_COUNTER.fetch_add(1, Ordering::Relaxed);

    format!("soroban-sql-sync-{now}-{counter}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::repository::QueryPhase;
    use axum::{
        body::{self, Body},
        http::Request,
    };
    use serde_json::Value;
    use std::sync::atomic::AtomicUsize;
    use time::macros::datetime;
    use tower::ServiceExt;

    /// `FakeStore` panics when asked for this contract's events.
    const PANICKING_CONTRACT: &str = "contract-panics";

    /// `FakeStore` never answers the count query for this contract.
    const HANGING_COUNT_CONTRACT: &str = "contract-count-hangs";

    /// `FakeStore` answers the count for this contract, but never the page.
    const HANGING_PAGE_CONTRACT: &str = "contract-page-hangs";

    /// `FakeStore` simulates PostgreSQL canceling the query via `statement_timeout`.
    const PG_TIMEOUT_CONTRACT: &str = "contract-pg-timeout";

    /// `FakeStore` takes `SLOW_QUERY * 2` for the combined read on this contract.
    const SLOW_CONTRACT: &str = "contract-slow";
    const SLOW_QUERY: Duration = Duration::from_secs(2);

    const EVENTS_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

    /// How `FakeStore` answers the health check.
    #[derive(Clone, Copy)]
    enum Database {
        Up,
        Down,
        Hanging,
    }

    #[derive(Clone)]
    struct FakeStore {
        database: Database,
        checkpoint_age: Option<Duration>,
        latest_ledger: Option<i64>,
        events: Arc<Vec<ContractEvent>>,
        page_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl EventStore for FakeStore {
        async fn ping(&self) -> Result<()> {
            match self.database {
                Database::Up => Ok(()),
                Database::Down => Err(anyhow::anyhow!("connection refused")),
                Database::Hanging => std::future::pending().await,
            }
        }

        async fn checkpoint_age(&self) -> Result<Option<Duration>> {
            Ok(self.checkpoint_age)
        }

        async fn latest_ledger(&self) -> Result<Option<i64>> {
            Ok(self.latest_ledger)
        }

        async fn events_page_by_contract(
            &self,
            contract_id: &str,
            filters: &EventFilters,
            _timeout: Duration,
            phase: Option<&QueryPhaseTracker>,
        ) -> Result<(i64, Vec<ContractEvent>)> {
            assert_ne!(contract_id, PANICKING_CONTRACT, "secret panic detail");
            match contract_id {
                HANGING_COUNT_CONTRACT => {
                    if let Some(phase) = phase {
                        phase.set(QueryPhase::Count);
                    }
                    std::future::pending().await
                }
                HANGING_PAGE_CONTRACT => {
                    if let Some(phase) = phase {
                        phase.set(QueryPhase::Page);
                    }
                    std::future::pending().await
                }
                PG_TIMEOUT_CONTRACT => {
                    if let Some(phase) = phase {
                        phase.set(QueryPhase::Count);
                    }
                    return Err(anyhow::Error::new(QueryTimeoutError));
                }
                SLOW_CONTRACT => {
                    if let Some(phase) = phase {
                        phase.set(QueryPhase::Count);
                    }
                    tokio::time::sleep(SLOW_QUERY).await;
                    if let Some(phase) = phase {
                        phase.set(QueryPhase::Page);
                    }
                    tokio::time::sleep(SLOW_QUERY).await;
                }
                _ => {}
            }
            self.page_calls.fetch_add(1, Ordering::SeqCst);
            let matching = self.filtered_events(contract_id, filters);
            let total = matching.len() as i64;
            let page = matching
                .into_iter()
                .skip(filters.offset as usize)
                .take(filters.limit as usize)
                .collect();
            Ok((total, page))
        }
    }

    impl FakeStore {
        fn filtered_events(&self, contract_id: &str, filters: &EventFilters) -> Vec<ContractEvent> {
            let mut events = self
                .events
                .iter()
                .filter(|event| event.contract_id == contract_id)
                .filter(|event| {
                    filters
                        .from_ledger
                        .is_none_or(|from_ledger| event.ledger_seq >= from_ledger)
                })
                .filter(|event| {
                    filters
                        .to_ledger
                        .is_none_or(|to_ledger| event.ledger_seq <= to_ledger)
                })
                .filter(|event| {
                    filters
                        .event_type
                        .as_ref()
                        .is_none_or(|event_type| event.event_type.as_ref() == Some(event_type))
                })
                .cloned()
                .collect::<Vec<_>>();

            events.sort_by(|left, right| {
                right
                    .ledger_seq
                    .cmp(&left.ledger_seq)
                    .then_with(|| right.id.cmp(&left.id))
            });
            events
        }
    }

    fn test_router(events: Vec<ContractEvent>) -> Router {
        test_router_with_cors(events, &[])
    }

    fn test_router_with_cors(events: Vec<ContractEvent>, cors_origins: &[HeaderValue]) -> Router {
        test_router_with(events, cors_origins, EVENTS_QUERY_TIMEOUT)
    }

    fn test_router_with(
        events: Vec<ContractEvent>,
        cors_origins: &[HeaderValue],
        events_query_timeout: Duration,
    ) -> Router {
        create_router_with_store(
            Arc::new(FakeStore {
                database: Database::Up,
                checkpoint_age: None,
                latest_ledger: Some(1_001),
                events: Arc::new(events),
                page_calls: Arc::default(),
            }),
            ListenerStatus::default(),
            cors_origins,
            events_query_timeout,
        )
    }

    fn event(id: i64, contract_id: &str, ledger_seq: i64, event_type: &str) -> ContractEvent {
        ContractEvent {
            id,
            event_id: Some(format!("evt-{id}")),
            ledger_seq,
            tx_hash: format!("tx-{id}"),
            contract_id: contract_id.to_string(),
            event_type: Some(event_type.to_string()),
            topics: Some("[\"transfer\"]".to_string()),
            data: Some(serde_json::json!({ "amount": id })),
            ledger_closed_at: Some(datetime!(2026-01-01 00:00 UTC)),
            created_at: datetime!(2026-01-01 00:00 UTC),
        }
    }

    async fn json_body(response: Response) -> Value {
        let bytes = body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn health_returns_status_and_correlation_id() {
        let (router, _running) = health_router(Database::Up, Some(Duration::from_secs(5)));
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("x-correlation-id", "test-request-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("x-correlation-id")
                .unwrap()
                .to_str()
                .unwrap(),
            "test-request-1"
        );

        let body = json_body(response).await;
        assert_eq!(body["status"], "ok");
        assert_eq!(body["database"], "connected");
        assert_eq!(body["ingestion"], "running");
        assert_eq!(body["latest_ledger"], 1_001);
        assert!(body["last_refreshed_at"].is_string());
    }

    #[tokio::test]
    async fn invalid_correlation_ids_are_replaced_with_a_generated_value() {
        let (router, _running) = health_router(Database::Up, Some(Duration::from_secs(5)));
        for bad in ["has space", "bad/id", &"a".repeat(129)] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/health")
                        .header("x-correlation-id", bad)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let echoed = response
                .headers()
                .get("x-correlation-id")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            assert_ne!(echoed, bad);
            assert!(echoed.starts_with("soroban-sql-sync-"), "{echoed}");
        }

        let valid = "Trace_id.1-OK";
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("x-correlation-id", valid)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response
                .headers()
                .get("x-correlation-id")
                .unwrap()
                .to_str()
                .unwrap(),
            valid
        );
    }

    /// A router whose listener runs until the returned guard is dropped.
    fn health_router(
        database: Database,
        checkpoint_age: Option<Duration>,
    ) -> (Router, crate::ingest::listener::RunningGuard) {
        let listener = ListenerStatus::default();
        let running = listener.mark_running();
        let store = FakeStore {
            database,
            checkpoint_age,
            latest_ledger: Some(1_001),
            events: Arc::default(),
            page_calls: Arc::default(),
        };
        let router = create_router_with_store(Arc::new(store), listener, &[], EVENTS_QUERY_TIMEOUT);
        (router, running)
    }

    async fn get_health(router: &Router) -> (StatusCode, Value) {
        let request = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        (response.status(), json_body(response).await)
    }

    // Paused time skips the timeout instead of waiting for it.
    #[tokio::test(start_paused = true)]
    async fn health_returns_503_when_the_database_is_down() {
        let (router, _running) = health_router(Database::Down, Some(Duration::ZERO));
        let (status, body) = get_health(&router).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "unavailable");
        assert_eq!(body["database"], "unavailable");
        assert_eq!(body["ingestion"], "stalled");
        assert_eq!(body["latest_ledger"], serde_json::Value::Null);
        assert_eq!(body["last_refreshed_at"], serde_json::Value::Null);
    }

    // #231: a database that does not answer in time is slow, not unreachable;
    // stored events can still be served, so this is a degraded 200.
    #[tokio::test(start_paused = true)]
    async fn health_is_degraded_when_the_database_does_not_answer_in_time() {
        let (router, _running) = health_router(Database::Hanging, Some(Duration::ZERO));
        let (status, body) = get_health(&router).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["database"], "slow");
        assert_eq!(body["ingestion"], "running");
        assert_eq!(body["latest_ledger"], serde_json::Value::Null);
        assert_eq!(body["last_refreshed_at"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn health_returns_null_refresh_timestamp_before_first_checkpoint() {
        let (router, _running) = health_router(Database::Up, None);
        let (status, body) = get_health(&router).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["last_refreshed_at"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn health_reports_stopped_ingestion_once_the_listener_ends() {
        let (router, running) = health_router(Database::Up, Some(Duration::from_secs(5)));
        drop(running);

        let (status, body) = get_health(&router).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["database"], "connected");
        assert_eq!(body["ingestion"], "stopped");
    }

    #[tokio::test(start_paused = true)]
    async fn health_reports_stalled_ingestion() {
        let (router, _running) = health_router(Database::Up, Some(STALLED_AFTER * 2));
        tokio::time::advance(STALLED_AFTER * 2).await;

        let (status, body) = get_health(&router).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "degraded");
        assert_eq!(body["database"], "connected");
        assert_eq!(body["ingestion"], "stalled");
    }

    #[test]
    fn ingestion_state_follows_the_last_checkpoint() {
        let (recent, old) = (Duration::from_secs(5), STALLED_AFTER * 2);
        assert_eq!(ingestion_state(None, Some(recent)), "stopped");
        assert_eq!(ingestion_state(Some(old), Some(recent)), "running");
        assert_eq!(ingestion_state(Some(old), Some(old)), "stalled");
        assert_eq!(ingestion_state(Some(old), None), "stalled");
        // Just started: an old or missing checkpoint is not a stall yet.
        assert_eq!(ingestion_state(Some(recent), Some(old)), "running");
        assert_eq!(ingestion_state(Some(recent), None), "running");
    }

    #[tokio::test]
    async fn events_route_reads_total_and_page_with_one_store_call() {
        let events = (1..=7)
            .map(|seq| event(seq, "contract-a", seq, "transfer"))
            .collect::<Vec<_>>();
        let page_calls = Arc::new(AtomicUsize::new(0));
        let store = FakeStore {
            database: Database::Up,
            checkpoint_age: None,
            latest_ledger: Some(1_001),
            events: Arc::new(events),
            page_calls: page_calls.clone(),
        };
        let router = create_router_with_store(
            Arc::new(store),
            ListenerStatus::default(),
            &[],
            EVENTS_QUERY_TIMEOUT,
        );

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/events/contract-a?page=2&page_size=5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["total"], 7);
        assert_eq!(body["events"].as_array().unwrap().len(), 2);
        // One combined call supplies both the total and the page.
        assert_eq!(page_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn events_route_returns_event_id_and_ledger_close_time() {
        let response = test_router(vec![event(7, "contract-a", 123, "transfer")])
            .oneshot(
                Request::builder()
                    .uri("/events/contract-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        let event = &body["events"][0];
        assert_eq!(event["event_id"], "evt-7");
        assert_eq!(event["ledger_closed_at"], "2026-01-01T00:00:00Z");
        assert_eq!(event["created_at"], "2026-01-01T00:00:00Z");
    }

    #[tokio::test]
    async fn unknown_routes_return_json_404_with_the_error_shape() {
        let response = test_router(vec![])
            .oneshot(
                Request::builder()
                    .uri("/not-a-route")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(response.headers().contains_key("x-correlation-id"));
        assert_eq!(
            json_body(response).await,
            serde_json::json!({
                "error": "route not found",
                "code": "not_found",
            })
        );
    }

    #[tokio::test]
    async fn events_route_filters_and_paginates_large_datasets() {
        let mut events = (1..=1_001)
            .map(|seq| event(seq, "contract-a", seq, "transfer"))
            .collect::<Vec<_>>();
        events.push(event(2_000, "contract-b", 2_000, "transfer"));
        events.push(event(2_001, "contract-a", 2_001, "mint"));

        let response = test_router(events)
            .oneshot(
                Request::builder()
                    .uri("/events/contract-a?event_type=transfer&page=3&page_size=500")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = json_body(response).await;
        assert_eq!(body["contract_id"], "contract-a");
        assert_eq!(body["total"], 1_001);
        assert_eq!(body["page"], 3);
        assert_eq!(body["page_size"], 500);
        assert_eq!(body["events"].as_array().unwrap().len(), 1);
        assert_eq!(body["events"][0]["created_at"], "2026-01-01T00:00:00Z");
    }

    #[tokio::test]
    async fn a_panicking_handler_returns_500_and_the_server_keeps_running() {
        let router = test_router(vec![]);
        let get = |uri: String| {
            let router = router.clone();
            async move {
                router
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap()
            }
        };

        let response = get(format!("/events/{PANICKING_CONTRACT}")).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.headers().contains_key("x-correlation-id"));
        let body = json_body(response).await;
        assert_eq!(body["code"], "internal_error");
        assert_eq!(body["error"], "An internal server error occurred");

        let response = get("/events/contract-a".to_string()).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// Requests `/events/{contract_id}` and measures it on the paused clock.
    async fn timed_get_events(
        contract_id: &str,
        events_query_timeout: Duration,
    ) -> (Response, Duration) {
        let request = Request::builder()
            .uri(format!("/events/{contract_id}"))
            .body(Body::empty())
            .unwrap();
        let started = tokio::time::Instant::now();
        let response = test_router_with(vec![], &[], events_query_timeout)
            .oneshot(request)
            .await
            .unwrap();
        (response, started.elapsed())
    }

    async fn assert_timed_out_in_phase(response: Response, phase: &str) {
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key("x-correlation-id"));
        let message = if phase == "count" {
            "The count query took too long; narrow the filters or reduce the matching dataset"
        } else {
            "The page query took too long; reduce the page size or narrow the filters"
        };
        assert_eq!(
            json_body(response).await,
            serde_json::json!({
                "error": message,
                "code": "timeout",
            })
        );
    }

    // Paused time skips the timeout instead of waiting for it.
    #[tokio::test(start_paused = true)]
    async fn events_route_returns_503_timeout_when_the_store_never_answers() {
        let timeout = Duration::from_millis(750);
        for (contract_id, phase) in [
            (HANGING_COUNT_CONTRACT, "count"),
            (HANGING_PAGE_CONTRACT, "page"),
        ] {
            let (response, elapsed) = timed_get_events(contract_id, timeout).await;
            assert!(elapsed >= timeout, "{contract_id}: {elapsed:?}");
            // tokio timers have millisecond granularity
            assert!(
                elapsed <= timeout + Duration::from_millis(2),
                "{contract_id}: {elapsed:?}"
            );
            assert_timed_out_in_phase(response, phase).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_events_timeout_covers_the_combined_query() {
        // The combined count and page read takes SLOW_QUERY * 2. A timeout
        // after the count finished names the page phase.
        let (response, _) = timed_get_events(SLOW_CONTRACT, SLOW_QUERY * 3 / 2).await;
        assert_timed_out_in_phase(response, "page").await;

        let (response, _) = timed_get_events(SLOW_CONTRACT, SLOW_QUERY * 3).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    const DASHBOARD: &str = "https://dashboard.example.com";

    async fn request_from_origin(router: Router, method: Method, origin: &str) -> Response {
        let mut request = Request::builder()
            .method(method.clone())
            .uri("/events/contract-a")
            .header("origin", origin);
        if method == Method::OPTIONS {
            request = request
                .header("access-control-request-method", "GET")
                .header("access-control-request-headers", "x-correlation-id");
        }
        router
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn cors_headers_are_sent_to_allowed_origins_only() {
        let router = test_router_with_cors(vec![], &[HeaderValue::from_static(DASHBOARD)]);

        for method in [Method::GET, Method::OPTIONS] {
            let response = request_from_origin(router.clone(), method.clone(), DASHBOARD).await;
            assert_eq!(response.status(), StatusCode::OK, "{method}");
            let headers = response.headers();
            assert_eq!(headers["access-control-allow-origin"], DASHBOARD);
            if method == Method::OPTIONS {
                assert_eq!(headers["access-control-allow-methods"], "GET");
                assert_eq!(headers["access-control-allow-headers"], "x-correlation-id");
            }

            let response =
                request_from_origin(router.clone(), method.clone(), "https://evil.example").await;
            assert!(
                !response
                    .headers()
                    .contains_key("access-control-allow-origin"),
                "{method}"
            );
        }
    }

    #[tokio::test]
    async fn no_cors_headers_are_sent_by_default() {
        let response = request_from_origin(test_router(vec![]), Method::GET, DASHBOARD).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response
            .headers()
            .contains_key("access-control-allow-origin"));
    }

    #[tokio::test]
    async fn events_route_rejects_invalid_pagination() {
        let response = test_router(vec![])
            .oneshot(
                Request::builder()
                    .uri("/events/contract-a?page=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let body = json_body(response).await;
        assert_eq!(body["code"], "bad_request");
        assert_eq!(body["error"], "page must be greater than or equal to 1");
    }

    async fn get_events_status(router: Router, query: &str) -> Response {
        router
            .oneshot(
                Request::builder()
                    .uri(format!("/events/contract-a?{query}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn events_route_rejects_page_sizes_outside_1_to_500() {
        for page_size in ["0", "501", "-1"] {
            let response =
                get_events_status(test_router(vec![]), &format!("page_size={page_size}")).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "page_size={page_size}"
            );
            let body = json_body(response).await;
            assert_eq!(body["code"], "bad_request");
            assert_eq!(body["error"], "page_size must be between 1 and 500");
        }
    }

    #[tokio::test]
    async fn events_route_accepts_the_page_size_limits() {
        for page_size in ["1", "500"] {
            let response =
                get_events_status(test_router(vec![]), &format!("page_size={page_size}")).await;
            assert_eq!(response.status(), StatusCode::OK, "page_size={page_size}");
        }
    }

    #[tokio::test]
    async fn events_route_rejects_negative_page_and_ledger_bounds() {
        for query in ["page=-1", "from_ledger=-5", "to_ledger=-1"] {
            let response = get_events_status(test_router(vec![]), query).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
            let body = json_body(response).await;
            assert_eq!(body["code"], "bad_request");
        }
    }

    #[tokio::test]
    async fn events_route_rejects_a_ledger_range_that_runs_backwards() {
        let response = get_events_status(test_router(vec![]), "from_ledger=20&to_ledger=10").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = json_body(response).await;
        assert_eq!(body["code"], "bad_request");
        assert_eq!(
            body["error"],
            "from_ledger must be less than or equal to to_ledger"
        );

        // equal bounds are a valid single-ledger query
        let response = get_events_status(test_router(vec![]), "from_ledger=10&to_ledger=10").await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn events_route_rejects_a_page_that_overflows_the_offset() {
        let response = get_events_status(
            test_router(vec![]),
            &format!("page={}&page_size=500", i64::MAX),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = json_body(response).await;
        assert_eq!(body["code"], "bad_request");
        assert_eq!(
            body["error"],
            "page and page_size produce an invalid offset"
        );
    }

    #[tokio::test]
    async fn events_route_returns_json_errors_for_non_numeric_parameters() {
        for param in ["page", "page_size", "from_ledger", "to_ledger"] {
            let response = get_events_status(test_router(vec![]), &format!("{param}=abc")).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{param}");
            assert!(
                response.headers().contains_key("x-correlation-id"),
                "{param}: missing x-correlation-id"
            );
            let body = json_body(response).await;
            assert_eq!(body["code"], "bad_request", "{param}");
            let message = body["error"].as_str().unwrap();
            assert!(
                message.starts_with("invalid query parameter:") && message.contains(param),
                "{param}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn metrics_route_serves_prometheus_text_and_counts_requests() {
        let router = test_router(vec![]);
        let health = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/plain; version=0.0.4"));
        let bytes = body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();

        for name in [
            "soroban_sync_events_ingested_total",
            "soroban_sync_decode_errors_total",
            "soroban_sync_rpc_errors_total",
            "soroban_sync_http_requests_total",
            "soroban_sync_http_request_duration_seconds",
        ] {
            assert!(text.contains(&format!("# TYPE {name} ")), "{name}\n{text}");
        }
        assert!(
            text.contains(
                "soroban_sync_http_requests_total{method=\"GET\",route=\"/health\",status=\"200\"}"
            ),
            "{text}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn events_route_returns_503_timeout_when_postgres_cancels_query() {
        let timeout = Duration::from_secs(30);
        let (response, elapsed) = timed_get_events(PG_TIMEOUT_CONTRACT, timeout).await;
        assert!(
            elapsed < Duration::from_millis(10),
            "server-side statement_timeout should return immediately without waiting for tokio timeout: {elapsed:?}"
        );
        assert_timed_out_in_phase(response, "count").await;
    }

    #[tokio::test]
    async fn events_route_forwards_timeout_budget_to_store() {
        struct RecordingStore(Arc<std::sync::Mutex<Option<Duration>>>);

        #[async_trait]
        impl EventStore for RecordingStore {
            async fn ping(&self) -> Result<()> {
                Ok(())
            }
            async fn checkpoint_age(&self) -> Result<Option<Duration>> {
                Ok(None)
            }
            async fn latest_ledger(&self) -> Result<Option<i64>> {
                Ok(Some(1))
            }
            async fn events_page_by_contract(
                &self,
                _contract_id: &str,
                _filters: &EventFilters,
                timeout: Duration,
                _phase: Option<&QueryPhaseTracker>,
            ) -> Result<(i64, Vec<ContractEvent>)> {
                *self.0.lock().unwrap() = Some(timeout);
                Ok((0, vec![]))
            }
        }

        let recorded = Arc::new(std::sync::Mutex::new(None));
        let budget = Duration::from_millis(4_321);
        let router = create_router_with_store(
            Arc::new(RecordingStore(Arc::clone(&recorded))),
            ListenerStatus::default(),
            &[],
            budget,
        );

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/events/contract-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(*recorded.lock().unwrap(), Some(budget));
    }
}
