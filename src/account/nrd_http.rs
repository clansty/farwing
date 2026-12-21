//! HTTPS-only NRD endpoint recovery. Request semantics are defined in api.rs;
//! DNS, TLS and HTTP framing remain the HTTP library's responsibility.

use std::{
    error::Error as _,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::account::edition::Edition;
use anyhow::{Context, Result};
use bytes::Bytes;
use reqwest::{Client, Method, StatusCode, header::HeaderMap};
use tracing::Instrument;

const DOMESTIC_PRIMARY: &str = "https://api.nrd.nie.163.com";
const DOMESTIC_PRIMARY_HOST: &str = "api.nrd.nie.163.com";
/// Official 4.51 direct-IP HTTPS fallback addresses (used via reqwest DNS
/// override for `api.nrd.nie.163.com` so strict TLS SNI + certificate
/// verification remains enforced).
/// 移除 106.2.57.57：该地址与生产账号数据不兼容，会返回 400 code=1001/1002。
const DIRECT_IP_FALLBACKS: [Ipv4Addr; 1] = [Ipv4Addr::new(123, 58, 184, 232)];
const PRIMARY_RECOVERY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryPolicy {
    /// Queries and protocol replies which permit resending the same body.
    Replayable,
    /// Recover only when DNS/TCP/TLS failed before an HTTP request was sent.
    ConnectOnly,
}

#[derive(Default)]
struct Route {
    index: usize,
    generation: u64,
    requests: u32,
    power_epoch: u64,
    fallback_since: Option<Instant>,
}

impl Route {
    fn select(&mut self, epoch: u64, now: Instant) -> (RouteAttempt, Option<&'static str>) {
        let mut switched_reason = None;
        if self.power_epoch != epoch {
            if self.index != 0 {
                switched_reason = Some("系统电源期次变化，NRD HTTPS 路由已切回主端点");
            }
            self.index = 0;
            self.fallback_since = None;
            self.power_epoch = epoch;
            self.generation = self.generation.wrapping_add(1);
        } else {
            self.requests = self.requests.wrapping_add(1);
            let count_recovery = self.requests != 0 && self.requests.is_multiple_of(100);
            let time_recovery = self
                .fallback_since
                .is_some_and(|t| now.saturating_duration_since(t) >= PRIMARY_RECOVERY_INTERVAL);
            if self.index != 0 && (count_recovery || time_recovery) {
                self.index = 0;
                self.fallback_since = None;
                self.generation = self.generation.wrapping_add(1);
                switched_reason = Some("NRD HTTPS routing returned to primary endpoint");
            }
        }
        (
            RouteAttempt {
                index: self.index,
                generation: self.generation,
            },
            switched_reason,
        )
    }

    fn failed(
        &mut self,
        selected: RouteAttempt,
        visited: &[bool],
        endpoints_len: usize,
        now: Instant,
    ) -> Option<RouteAttempt> {
        let current = self.generation == selected.generation && self.index == selected.index;
        if current {
            self.index = (selected.index + 1) % endpoints_len;
            self.fallback_since = if self.index == 0 { None } else { Some(now) };
            self.generation = self.generation.wrapping_add(1);
        }
        // A concurrent request may have found a working route. Prefer it, but
        // never revisit an endpoint already attempted by this logical request.
        (0..endpoints_len)
            .map(|offset| (self.index + offset) % endpoints_len)
            .find(|&index| !visited[index])
            .map(|index| RouteAttempt {
                index,
                // Once superseded, this operation may finish using another
                // endpoint, but must not republish an obsolete route decision.
                generation: if current {
                    self.generation
                } else {
                    selected.generation
                },
            })
    }

    fn succeeded(&mut self, selected: RouteAttempt, now: Instant) {
        if self.generation == selected.generation {
            self.index = selected.index;
            if selected.index == 0 {
                self.fallback_since = None;
            } else {
                self.fallback_since.get_or_insert(now);
            }
            // Also protect success on the same endpoint from older failures.
            self.generation = self.generation.wrapping_add(1);
        }
    }
}

#[derive(Clone, Copy)]
struct RouteAttempt {
    index: usize,
    generation: u64,
}

#[derive(Clone)]
struct EndpointSpec {
    base_url: String,
    resolve_primary: Option<Ipv4Addr>,
}

#[derive(Clone)]
struct EndpointRoute {
    client: Client,
    base_url: String,
}

struct EndpointPool {
    power_epoch: u64,
    endpoints: Vec<EndpointRoute>,
}

#[derive(Clone)]
pub(crate) struct NrdHttp {
    edition: Edition,
    specs: Arc<[EndpointSpec]>,
    pool: Arc<Mutex<Option<EndpointPool>>>,
    route: Arc<Mutex<Route>>,
}

fn build_client(resolve_primary: Option<Ipv4Addr>) -> Result<Client> {
    let mut builder = crate::transport::http_client()
        .https_only(true)
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        // Leave time in the 30s API budget for another HTTPS endpoint
        // when DNS, TCP or TLS on the preferred route stops responding.
        .connect_timeout(Duration::from_secs(5))
        .gzip(true)
        .user_agent(concat!("OpenUUYC/", env!("CARGO_PKG_VERSION")));
    if let Some(ip) = resolve_primary {
        builder = builder.resolve(DOMESTIC_PRIMARY_HOST, SocketAddr::new(IpAddr::V4(ip), 443));
    }
    builder.build().context("build NRD HTTPS client")
}

fn build_endpoints(specs: &[EndpointSpec]) -> Result<Vec<EndpointRoute>> {
    let mut default_client = None;
    let mut endpoints = Vec::with_capacity(specs.len());
    for spec in specs {
        let client = match spec.resolve_primary {
            None => {
                if default_client.is_none() {
                    default_client = Some(build_client(None)?);
                }
                default_client.as_ref().unwrap().clone()
            }
            Some(ip) => build_client(Some(ip))?,
        };
        endpoints.push(EndpointRoute {
            client,
            base_url: spec.base_url.clone(),
        });
    }
    Ok(endpoints)
}

impl NrdHttp {
    pub(crate) fn for_edition(edition: Edition) -> Result<Self> {
        // 按版本拆分开故障转移路由与连接池，防止国内/国际端点列表与退避状态相互污染或越界。
        static ROUTES: [OnceLock<Arc<Mutex<Route>>>; 2] = [OnceLock::new(), OnceLock::new()];
        static POOLS: [OnceLock<Arc<Mutex<Option<EndpointPool>>>>; 2] =
            [OnceLock::new(), OnceLock::new()];
        let profile = edition.profile();
        let mut specs: Vec<EndpointSpec> = profile
            .endpoints
            .iter()
            .map(|url| EndpointSpec {
                base_url: (*url).to_owned(),
                resolve_primary: None,
            })
            .collect();
        // 直连 IP 兜底仅面向国内版 api.nrd.nie.163.com，国际版不混用国内 IP。
        if edition == Edition::Domestic {
            for ip in DIRECT_IP_FALLBACKS {
                specs.push(EndpointSpec {
                    base_url: DOMESTIC_PRIMARY.to_owned(),
                    resolve_primary: Some(ip),
                });
            }
        }
        let specs: Arc<[EndpointSpec]> = specs.into();
        let pool = Arc::clone(POOLS[edition.index()].get_or_init(Default::default));
        // 首次调用时同步构建，保持构建错误在初始化阶段即暴露。
        let epoch = crate::platform::suspend::state().epoch;
        {
            let mut guard = pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_none() {
                *guard = Some(EndpointPool {
                    power_epoch: epoch,
                    endpoints: build_endpoints(&specs)?,
                });
            }
        }
        Ok(Self {
            edition,
            specs,
            pool,
            route: Arc::clone(ROUTES[edition.index()].get_or_init(Default::default)),
        })
    }

    pub(crate) fn ipv4_route(&self) -> Self {
        let specs: Arc<[EndpointSpec]> = Arc::from([EndpointSpec {
            base_url: self.edition.profile().ipv4_endpoint.to_owned(),
            resolve_primary: None,
        }]);
        Self {
            edition: self.edition,
            specs,
            pool: Arc::new(Mutex::new(None)),
            route: Arc::new(Mutex::new(Route::default())),
        }
    }

    async fn endpoints_for_epoch(&self, epoch: u64) -> Result<Vec<EndpointRoute>> {
        {
            let guard = self
                .pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pool) = guard.as_ref()
                && pool.power_epoch == epoch
            {
                return Ok(pool.endpoints.clone());
            }
        }
        let specs = Arc::clone(&self.specs);
        // 跨休眠周期后重建 reqwest::Client，丢弃休眠前已失效的 keep-alive TCP 连接。
        let rebuilt = tokio::task::spawn_blocking(move || build_endpoints(&specs))
            .await
            .context("rebuild NRD HTTPS client task interrupted")??;
        let mut guard = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pool) = guard.as_ref()
            && pool.power_epoch == epoch
        {
            return Ok(pool.endpoints.clone());
        }
        let endpoints = rebuilt.clone();
        *guard = Some(EndpointPool {
            power_epoch: epoch,
            endpoints: rebuilt,
        });
        tracing::info!(
            edition = ?self.edition,
            power_epoch = epoch,
            "rebuilt NRD HTTPS client pool for new power epoch"
        );
        Ok(endpoints)
    }

    pub(crate) async fn send(
        &self,
        method: Method,
        path: &str,
        headers: HeaderMap,
        body: Vec<u8>,
        timeout: Duration,
        retry: RetryPolicy,
    ) -> Result<(StatusCode, Bytes, HeaderMap)> {
        static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
        let request_group = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        let start_power = crate::platform::suspend::state();
        let endpoints = self.endpoints_for_epoch(start_power.epoch).await?;
        let deadline = Instant::now() + timeout;
        let (mut selected, switched_reason) = {
            let mut route = self
                .route
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            route.select(start_power.epoch, Instant::now())
        };
        if let Some(reason) = switched_reason {
            tracing::info!(edition = ?self.edition, reason);
        }
        let mut visited = vec![false; endpoints.len()];
        for attempt in 0..endpoints.len() {
            let index = selected.index;
            visited[index] = true;
            let endpoint = &endpoints[index];
            let remaining = deadline.saturating_duration_since(Instant::now());
            // Split the budget across failover endpoints only for standard replayable
            // requests. ConnectOnly operations (which cannot retry after connect) and
            // long-poll endpoints (> 30s) must retain their full contract timeout so
            // waiting for remote confirmation or QR scan does not abort prematurely
            // and poison a healthy primary route.
            let attempt_timeout = if retry == RetryPolicy::Replayable
                && timeout <= Duration::from_secs(30)
                && attempt + 1 < endpoints.len()
            {
                remaining.min((remaining / 2).max(Duration::from_millis(750)))
            } else {
                remaining
            };
            let mut request = endpoint
                .client
                .request(method.clone(), format!("{}{path}", endpoint.base_url))
                .headers(headers.clone())
                .timeout(attempt_timeout);
            if !body.is_empty() || method == Method::POST || method == Method::PUT {
                request = request.body(body.clone());
            }
            let span = tracing::info_span!(
                "nrd_http",
                request_group,
                route_index = index,
                attempt,
                ?retry
            );
            let response =
                crate::transport::http::send(crate::transport::http::Operation::Nrd, request)
                    .instrument(span.clone())
                    .await;
            let outcome = match response {
                Ok(response) => {
                    let status = response.status();
                    let response_headers = response.headers().clone();
                    match response.bytes().instrument(span).await {
                        Ok(bytes) => {
                            let now_power = crate::platform::suspend::state();
                            let same_power =
                                !now_power.suspended && now_power.epoch == start_power.epoch;
                            if status == StatusCode::NOT_FOUND || status.is_server_error() {
                                if same_power {
                                    let next = self.failed(selected, &visited, endpoints.len());
                                    if retry == RetryPolicy::Replayable
                                        && Instant::now() < deadline
                                        && let Some(next) = next
                                    {
                                        tracing::warn!(
                                            request_group,
                                            path,
                                            %status,
                                            route_index = index,
                                            next_route = next.index,
                                            attempt,
                                            "NRD HTTPS failover status; trying another endpoint"
                                        );
                                        selected = next;
                                        continue;
                                    }
                                }
                            } else if same_power {
                                self.succeeded(selected);
                            }
                            return Ok((status, bytes, response_headers));
                        }
                        Err(error) => (error, false),
                    }
                }
                Err(error) => (error, true),
            };
            let (error, before_response) = outcome;
            let now_power = crate::platform::suspend::state();
            if now_power.suspended || now_power.epoch != start_power.epoch {
                // 休眠冻结引发的超时或断连不代表当前端点故障，避免污染主路由。
                return Err(error).with_context(|| {
                    format!(
                        "NRD HTTPS request interrupted by system suspend (route {index}, attempt {})",
                        attempt + 1
                    )
                });
            }
            if retryable_transport_error(&error, before_response) {
                // Repair the route for subsequent operations even when this
                // particular business operation cannot safely be sent again.
                let next = self.failed(selected, &visited, endpoints.len());
                if (retry == RetryPolicy::Replayable || (before_response && error.is_connect()))
                    && Instant::now() < deadline
                    && let Some(next) = next
                {
                    tracing::warn!(
                        request_group,
                        path,
                        route_index = index,
                        next_route = next.index,
                        attempt,
                        "NRD HTTPS transport failed; trying another endpoint"
                    );
                    selected = next;
                    continue;
                }
            }
            return Err(error).with_context(|| {
                format!(
                    "NRD HTTPS request failed (route {index}, attempt {})",
                    attempt + 1
                )
            });
        }
        unreachable!("the last attempt always returns its response or error")
    }

    fn failed(
        &self,
        selected: RouteAttempt,
        visited: &[bool],
        endpoints_len: usize,
    ) -> Option<RouteAttempt> {
        let mut route = self
            .route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        route.failed(selected, visited, endpoints_len, Instant::now())
    }

    fn succeeded(&self, selected: RouteAttempt) {
        let mut route = self
            .route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        route.succeeded(selected, Instant::now());
    }
}

fn retryable_transport_error(error: &reqwest::Error, before_response: bool) -> bool {
    if error.is_connect() || error.is_timeout() {
        return true;
    }
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(http) = cause.downcast_ref::<hyper::Error>() {
            // An incomplete body is not an empty response. Never turn a body
            // parse/decompression failure into a replay of a state-changing POST.
            if http.is_parse() || http.is_user() {
                return false;
            }
            if before_response && (http.is_incomplete_message() || http.is_closed()) {
                return true;
            }
        }
        if let Some(io) = cause.downcast_ref::<io::Error>()
            && (matches!(
                io.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::NotConnected
            ) || (before_response && io.kind() == io::ErrorKind::UnexpectedEof))
        {
            return true;
        }
        source = cause.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_ip_fallbacks_exclude_incompatible_address() {
        assert!(!DIRECT_IP_FALLBACKS.contains(&Ipv4Addr::new(106, 2, 57, 57)));
        assert_eq!(DIRECT_IP_FALLBACKS, [Ipv4Addr::new(123, 58, 184, 232)]);
    }

    #[test]
    fn route_resets_to_primary_on_power_epoch_change() {
        let now = Instant::now();
        let mut route = Route::default();
        let (first, reason) = route.select(1, now);
        assert_eq!(first.index, 0);
        assert!(reason.is_none());

        let next = route
            .failed(first, &[true, false, false], 3, now)
            .expect("should move to fallback");
        assert_eq!(next.index, 1);
        route.succeeded(next, now);
        assert_eq!(route.index, 1);
        assert_eq!(route.fallback_since, Some(now));

        // 电源期次推进后立即回切主端点。
        let (after_resume, reason) = route.select(2, now + Duration::from_secs(1));
        assert_eq!(after_resume.index, 0);
        assert!(reason.is_some());
        assert_eq!(route.power_epoch, 2);
        assert!(route.fallback_since.is_none());
    }

    #[test]
    fn route_returns_to_primary_after_recovery_interval() {
        let t0 = Instant::now();
        let mut route = Route::default();
        let (first, _) = route.select(5, t0);
        let fallback = route
            .failed(first, &[true, false], 2, t0)
            .expect("should switch to fallback");
        assert_eq!(fallback.index, 1);

        // 未满 60 秒保持在备选端点。
        let (before, reason) = route.select(5, t0 + Duration::from_secs(59));
        assert_eq!(before.index, 1);
        assert!(reason.is_none());

        // 满 60 秒自动回切主端点。
        let (after, reason) = route.select(5, t0 + PRIMARY_RECOVERY_INTERVAL);
        assert_eq!(after.index, 0);
        assert!(reason.is_some());
        assert!(route.fallback_since.is_none());
    }

    #[test]
    fn stale_failure_does_not_override_newer_route_decision() {
        let now = Instant::now();
        let mut route = Route::default();
        let (first, _) = route.select(3, now);
        let fallback = route.failed(first, &[true, false, false], 3, now).unwrap();
        assert_eq!(fallback.index, 1);

        // 模拟并发下路由已被更新为 0，旧请求的失败不应再次切换路由。
        let (recovered, _) = route.select(4, now);
        assert_eq!(recovered.index, 0);
        let next = route.failed(fallback, &[false, true, false], 3, now);
        assert_eq!(route.index, 0);
        assert_eq!(next.unwrap().index, 0);
    }
}
