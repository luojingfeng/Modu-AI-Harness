//! Optional Responses connection reuse. Active sockets belong to the returned
//! stream; cancelling/dropping it closes the socket instead of pooling stale state.
use std::collections::{HashMap, VecDeque, hash_map::RandomState};
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use futures::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};

use crate::{
    ChatRequest, ClientError, EventStream, FailureMetrics, RequestStage, StreamEvent, responses,
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Pool = Arc<Mutex<HashMap<String, Idle>>>;
const IDLE: Duration = Duration::from_secs(90);
const READ_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_IDLE: usize = 32;
const MAX_NEGATIVE: usize = 256;
const CAPABILITY_VERSION: u32 = 1;

#[derive(Clone, Copy, Hash)]
struct NegativeTtls {
    unsupported: Duration,
    transient: Duration,
}

impl Default for NegativeTtls {
    fn default() -> Self {
        Self {
            unsupported: Duration::from_secs(300),
            transient: Duration::from_secs(10),
        }
    }
}

type CapabilityKey = (u64, u64);

fn capability_key(
    endpoint: &str,
    token: &str,
    account: Option<&str>,
    subscription: bool,
    ttls: NegativeTtls,
) -> CapabilityKey {
    static HASHES: OnceLock<(RandomState, RandomState)> = OnceLock::new();
    let (a, b) = HASHES.get_or_init(|| (RandomState::new(), RandomState::new()));
    let identity = (
        endpoint,
        token,
        account,
        subscription,
        ttls,
        CAPABILITY_VERSION,
    );
    (a.hash_one(identity), b.hash_one(identity))
}

fn negative_cache() -> &'static Mutex<HashMap<CapabilityKey, Instant>> {
    static CACHE: OnceLock<Mutex<HashMap<CapabilityKey, Instant>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn negatively_cached(key: CapabilityKey) -> bool {
    let mut cache = negative_cache().lock().unwrap();
    cache.retain(|_, until| *until > Instant::now());
    cache.contains_key(&key)
}

fn remember_negative(key: CapabilityKey, ttl: Duration) {
    if ttl.is_zero() {
        return;
    }
    let mut cache = negative_cache().lock().unwrap();
    let now = Instant::now();
    cache.retain(|_, until| *until > now);
    if cache.len() >= MAX_NEGATIVE
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, until)| **until)
            .map(|(key, _)| *key)
    {
        cache.remove(&oldest);
    }
    // Cache policy must not make Instant arithmetic overflow.
    cache.insert(key, now + ttl.min(Duration::from_secs(3600)));
}

struct Idle {
    socket: Socket,
    fingerprint: u64,
    previous: Option<Previous>,
    since: Instant,
    steering: VecDeque<AcceptedSteer>,
    _lifecycle: Arc<AtomicBool>,
}

#[derive(Debug)]
struct Previous {
    id: String,
    settings: Value,
    input: Vec<Value>,
}

#[derive(Clone)]
pub(crate) struct Sessions {
    pool: Pool,
    controls: Arc<Mutex<HashMap<String, mpsc::Sender<Submission>>>>,
    lifetimes: Arc<Mutex<HashMap<String, Weak<AtomicBool>>>>,
    negative_ttls: NegativeTtls,
    progress_timeout: Duration,
}
impl Default for Sessions {
    fn default() -> Self {
        Self {
            pool: Pool::default(),
            controls: Arc::default(),
            lifetimes: Arc::default(),
            negative_ttls: NegativeTtls::default(),
            progress_timeout: READ_TIMEOUT,
        }
    }
}
impl std::fmt::Debug for Sessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesSessions").finish_non_exhaustive()
    }
}

fn settings(request: &Value) -> Value {
    let mut settings = request.clone();
    settings.as_object_mut().unwrap().remove("input");
    settings
}

fn create_event(request: &Value, previous: Option<&Previous>) -> Value {
    let mut event = request.clone();
    if let Some(previous) = previous {
        let input = request["input"].as_array().unwrap();
        if settings(request) == previous.settings && input.starts_with(&previous.input) {
            event["previous_response_id"] = json!(previous.id);
            event["input"] = json!(&input[previous.input.len()..]);
        }
    }
    event.as_object_mut().unwrap().remove("stream");
    event["type"] = json!("response.create");
    event
}

struct Submission {
    input: String,
    ack: oneshot::Sender<crate::SteerResult>,
}
#[derive(Debug)]
struct AcceptedSteer {
    id: String,
    input: String,
}

/// 复用池中 socket 前的**活性证明**。
///
/// 复用处的非阻塞 drain 只能看见**已经到达**的 Close：对端刚关闭、帧还在路上时，旧 socket 看
/// 起来是健康的，请求就死在上面（实测并发跑整套测试时 8 次里失败 2 次，第二个请求的事件是
/// 一条 `RequestMetrics` 加 `Err(StreamInterrupted("… request was not replayed"))`，而服务端从未
/// accept 第二条连接——即客户端复用了服务端已关闭的 socket）。
///
/// 只有 Pong 能回答"这条连接还在吗"，而且代价只在**复用**时付：新连接不做探测，探测的一个
/// RTT 相对于一个回合也可忽略。对端的 keepalive 控制帧不算数据，不得据此废弃健康连接
/// （`idle_ping_does_not_discard_a_healthy_socket`）。
///
/// 超时取 5s 而不是更短：**已关闭**的对端会立即回 EOF/Close，无论超时多长都不依赖它；超时只对
/// "活着但不应答"的对端生效，而误判健康连接为死连接的代价是丢掉 `previous_response_id` 增量
/// （下一轮得重发整段历史，输入 token 变多），所以宁可在"卡死的对端"上多等几秒。
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(5);

fn liveness_nonce() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

async fn socket_is_alive(socket: &mut Socket, nonce: u64) -> bool {
    let expected = nonce.to_be_bytes().to_vec();
    if socket
        .send(Message::Ping(expected.clone().into()))
        .await
        .is_err()
    {
        return false;
    }
    let deadline = tokio::time::Instant::now() + LIVENESS_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, socket.next()).await {
            // 沉默、流结束或错误：对端已经不在了（或不再应答）。
            Err(_) | Ok(None) | Ok(Some(Err(_))) => return false,
            Ok(Some(Ok(Message::Pong(payload)))) => {
                if payload.as_ref() == expected.as_slice() {
                    return true;
                }
            }
            // 对端自己的 keepalive：继续等我们的 Pong（不匹配的 Pong 由上面的分支继续等）。
            Ok(Some(Ok(Message::Ping(_)))) => {}
            // 空闲连接上出现其他数据（含 Close）：不当成健康连接。
            Ok(Some(Ok(_))) => return false,
        }
    }
}

impl Sessions {
    pub(crate) fn set_negative_cache_ttls(&mut self, unsupported: Duration, transient: Duration) {
        self.negative_ttls = NegativeTtls {
            unsupported,
            transient,
        };
    }

    pub(crate) fn forget_session(&self, session_id: &str) {
        if let Some(token) = self
            .lifetimes
            .lock()
            .unwrap()
            .remove(session_id)
            .and_then(|token| token.upgrade())
        {
            token.store(true, Ordering::SeqCst);
        }
        self.pool.lock().unwrap().remove(session_id);
        self.controls.lock().unwrap().remove(session_id);
    }

    pub(crate) async fn steer(
        &self,
        session_id: &str,
        input: &str,
    ) -> Result<crate::SteerResult, ClientError> {
        if input.trim().is_empty() || input.len() > 65_536 {
            return Ok(crate::SteerResult::Rejected {
                message: "Steering input must contain 1..65536 bytes".into(),
            });
        }
        let sender = self.controls.lock().unwrap().get(session_id).cloned();
        let Some(sender) = sender else {
            return Ok(crate::SteerResult::Unavailable);
        };
        let (ack, response) = oneshot::channel();
        if sender
            .try_send(Submission {
                input: input.to_owned(),
                ack,
            })
            .is_err()
        {
            return Ok(crate::SteerResult::Unavailable);
        }
        response.await.map_err(|_| ClientError::Parse("Steering acknowledgement unavailable; delivery status unknown, do not resend automatically".into()))
    }

    // Existing session-level tests use the same measured implementation.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn stream(
        &self,
        req: &ChatRequest,
        endpoint: &str,
        token: &str,
        account: Option<&str>,
        subscription: bool,
        max_chars: Option<usize>,
        scheduler: &Arc<crate::scheduler::Scheduler>,
    ) -> Result<Option<EventStream>, ClientError> {
        self.stream_measured(
            req,
            endpoint,
            token,
            account,
            subscription,
            max_chars,
            scheduler,
            &mut FailureMetrics::default(),
        )
        .await
    }

    /// None means a cached capability failure or handshake rejection occurred
    /// before any generation was submitted. Only this result permits SSE fallback.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn stream_measured(
        &self,
        req: &ChatRequest,
        endpoint: &str,
        token: &str,
        account: Option<&str>,
        subscription: bool,
        max_chars: Option<usize>,
        scheduler: &Arc<crate::scheduler::Scheduler>,
        metrics: &mut FailureMetrics,
    ) -> Result<Option<EventStream>, ClientError> {
        let started = Instant::now();
        metrics.transport = "websocket";
        metrics.stage = RequestStage::Prepare;
        let request = serde_json::to_value(responses::to_wire(req))
            .map_err(|e| ClientError::Parse(e.to_string()))?;
        let chars = request.to_string().chars().count();
        if let Some(limit) = max_chars
            && chars > limit
        {
            return Err(ClientError::RequestTooLarge { chars, limit });
        }
        let key = req
            .responses_options
            .session_id
            .as_ref()
            .unwrap()
            .to_string();
        let lifecycle = {
            let mut lifetimes = self.lifetimes.lock().unwrap();
            lifetimes.retain(|_, token| token.strong_count() > 0);
            if let Some(token) = lifetimes.get(&key).and_then(Weak::upgrade) {
                token
            } else {
                let token = Arc::new(AtomicBool::new(false));
                lifetimes.insert(key.clone(), Arc::downgrade(&token));
                token
            }
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (endpoint, token, account).hash(&mut hasher);
        let fingerprint = hasher.finish();
        let idle = {
            let mut pool = self.pool.lock().expect("Responses pool poisoned");
            pool.retain(|_, value| !value.steering.is_empty() || value.since.elapsed() < IDLE);
            pool.remove(&key)
        };
        if idle
            .as_ref()
            .is_some_and(|entry| !entry.steering.is_empty() && entry.fingerprint != fingerprint)
        {
            return Err(ClientError::Parse("Provider identity changed while steering awaited tool results; recover accepted input from the steering journal".into()));
        }
        let idle = idle.filter(|entry| entry.fingerprint == fingerprint);
        let capability = capability_key(endpoint, token, account, subscription, self.negative_ttls);
        if idle.is_none() && negatively_cached(capability) {
            return Ok(None);
        }
        metrics.pacing_wait_ms += crate::client::duration_ms(scheduler.start_measured().await);
        let mut idle = idle;
        // Check just before reuse, after pacing: a completed response can
        // be followed by a server Close while the socket is idle. Ping/Pong
        // are normal keepalives and must not discard a healthy connection.
        // Bound the nonblocking drain so a peer cannot delay submission with
        // an unending stream of control frames.
        if let Some(entry) = idle.as_mut()
            && entry.steering.is_empty()
        {
            let mut stale = false;
            let mut drained = 0;
            loop {
                if drained == 8 {
                    stale = true;
                    break;
                }
                match entry.socket.next().now_or_never() {
                    None => break,
                    Some(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => drained += 1,
                    Some(_) => {
                        stale = true;
                        break;
                    }
                }
            }
            if stale {
                idle = None;
            }
        }
        // 活性证明见 `socket_is_alive`：drain 看不见“还在路上”的 Close，而把请求交给一条对端
        // 已经关闭的 socket 只会换来一个必败的回合。探测失败就当池中没有可用连接，开新连接。
        if let Some(entry) = idle.as_mut()
            && entry.steering.is_empty()
            && !socket_is_alive(&mut entry.socket, liveness_nonce()).await
        {
            idle = None;
        }
        if idle.is_none() && negatively_cached(capability) {
            return Ok(None);
        }
        let (mut socket, previous, accepted) = if let Some(idle) = idle {
            (idle.socket, idle.previous, idle.steering)
        } else {
            let mut url = reqwest::Url::parse(endpoint)
                .map_err(|_| ClientError::Parse("Invalid Responses endpoint".into()))?;
            let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
            url.set_scheme(scheme)
                .map_err(|_| ClientError::Parse("Invalid WebSocket endpoint scheme".into()))?;
            let mut upgrade = url
                .as_str()
                .into_client_request()
                .map_err(|_| ClientError::Parse("Invalid WebSocket upgrade request".into()))?;
            let headers = upgrade.headers_mut();
            headers.insert(
                "authorization",
                format!("Bearer {token}")
                    .parse()
                    .map_err(|_| ClientError::Parse("Invalid authorization header".into()))?,
            );
            if subscription {
                headers.insert("originator", "codex_cli_rs".parse().unwrap());
            }
            if let Some(account) = account {
                headers.insert(
                    "chatgpt-account-id",
                    account
                        .parse()
                        .map_err(|_| ClientError::Parse("Invalid account header".into()))?,
                );
            }
            metrics.stage = RequestStage::Handshake;
            metrics.attempts += 1;
            metrics.handshake_attempts += 1;
            match tokio::time::timeout(
                Duration::from_secs(30),
                tokio_tungstenite::connect_async(upgrade),
            )
            .await
            {
                Ok(Ok((socket, _))) => {
                    negative_cache().lock().unwrap().remove(&capability);
                    (socket, None, VecDeque::new())
                }
                Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response))) => {
                    let code = response.status().as_u16();
                    if matches!(code, 429 | 503 | 529) {
                        let delay = crate::client::parse_retry_after(response.headers())
                            .unwrap_or(Duration::from_secs(1));
                        scheduler.cool_down(crate::scheduler::jitter(delay));
                    }
                    match code {
                        200..=299 | 400 | 404 | 405 | 426 | 501 => {
                            remember_negative(capability, self.negative_ttls.unsupported)
                        }
                        408 | 500 | 502 | 503 | 504 | 529 => {
                            remember_negative(capability, self.negative_ttls.transient)
                        }
                        429 => {} // A shared cooldown, never a capability decision.
                        _ => {
                            return Err(ClientError::Status {
                                code,
                                body: "Responses WebSocket handshake rejected".into(),
                            });
                        }
                    }
                    return Ok(None);
                }
                _ => {
                    remember_negative(capability, self.negative_ttls.transient);
                    return Ok(None);
                }
            }
        };
        let mut event = create_event(&request, previous.as_ref());
        if !accepted.is_empty() {
            // Queued steering belongs to the previous response on this socket.
            // Settings may change, but a compacted/divergent history needs caller
            // recovery from its accepted-input journal rather than silent loss.
            let previous = previous.as_ref().ok_or_else(|| {
                ClientError::Parse("Queued steering has no continuation state".into())
            })?;
            let input = request["input"].as_array().unwrap();
            if !input.starts_with(&previous.input) {
                return Err(ClientError::Parse("History changed while steering awaited tool results; recover accepted input from the steering journal".into()));
            }
            event["previous_response_id"] = json!(previous.id);
            event["input"] = json!(&input[previous.input.len()..]);
        }

        let encoded = event.to_string();
        let request_bytes = encoded.len();
        let request_chars = encoded.chars().count();
        metrics.request_bytes = Some(request_bytes);
        metrics.request_chars = Some(request_chars);
        metrics.stage = RequestStage::Send;
        metrics.attempts += 1;
        metrics.submitted = true;
        socket
            .send(Message::Text(encoded.into()))
            .await
            .map_err(|_| {
                ClientError::Parse(
                    "Responses WebSocket send failed; request was not replayed".into(),
                )
            })?;
        let (control_tx, control_rx) = mpsc::channel(16);
        if req.responses_options.steering {
            let mut controls = self.controls.lock().unwrap();
            if !lifecycle.load(Ordering::SeqCst) {
                controls.insert(key.clone(), control_tx.clone());
            }
        }
        let state = Active {
            started,
            scheduler: scheduler.clone(),
            lifecycle,
            controls: self.controls.clone(),
            control_tx,
            control_rx,
            submitted: VecDeque::new(),
            unsent: VecDeque::new(),
            accepted,
            current_response: None,
            held_done: None,
            completed_usage: crate::Usage::default(),
            current_usage: crate::Usage::default(),

            socket: Some(socket),
            pool: self.pool.clone(),
            key,
            fingerprint,
            parser: responses::StreamParser::new(),
            queue: VecDeque::from([Ok(StreamEvent::RequestMetrics {
                transport: "websocket",
                request_bytes,
                request_chars,
                retries: 0,
                headers_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            })]),
            may_retry_full: event.get("previous_response_id").is_some(),
            request,
            output: Vec::new(),
            response_id: None,
            ended: false,
            progress_deadline: tokio::time::Instant::now() + self.progress_timeout,
            progress_timeout: self.progress_timeout,
        };
        Ok(Some(Box::pin(futures::stream::unfold(
            state,
            |mut state| async move {
                loop {
                    if let Some(event) = state.queue.pop_front() {
                        return Some((event, state));
                    }
                    if state.ended {
                        return None;
                    }
                    let frame = tokio::select! {
                        command = state.control_rx.recv() => {
                            if let Some(command) = command {
                                if state.unsent.len() + state.submitted.len() + state.accepted.len() >= 16 {
                                    let _ = command.ack.send(crate::SteerResult::Rejected { message: "Too many pending steering inputs".into() });
                                } else { state.unsent.push_back(command); state.send_queued().await; }
                            }
                            continue;
                        }
                        frame = tokio::time::timeout_at(state.progress_deadline, state.socket.as_mut().unwrap().next()) => frame,
                    };
                    match frame {
                    Ok(Some(Ok(Message::Text(text)))) => {
                        state.progress_deadline = tokio::time::Instant::now() + state.progress_timeout;
                        let raw: Value = match serde_json::from_str(&text) { Ok(raw) => raw, Err(_) => { state.fail("Invalid Responses WebSocket event"); continue; } };
                        // 连接寿命耗尽不是请求格式错误；关闭旧连接，让宿主带已保存上下文有界续跑。
                        // 此处不重发请求，避免重复输出或重复执行已完成的工具。
                        if raw["type"] == "error"
                            && raw.get("error").unwrap_or(&raw).get("code").and_then(Value::as_str)
                                == Some("websocket_connection_limit_reached")
                        {
                            state.fail_transport("Responses WebSocket connection expired [websocket_connection_limit_reached]; continue on a new connection with saved history");
                            continue;
                        }
                        if state.steering_event(&raw).await { continue; }
                        // Explicit missing-context rejection means no generation
                        // started. Retry once using the full local native history.
                        let missing_previous = serde_json::from_str::<Value>(&text).ok().is_some_and(|v| {
                            v["type"] == "error" && matches!(v.get("error").unwrap_or(&v).get("code").and_then(Value::as_str),
                                Some("previous_response_not_found" | "previous_response_id_not_found"))
                        });
                        if missing_previous && !state.accepted.is_empty() {
                            state.fail("Queued steering context expired; recover accepted input from the journal");
                            continue;
                        }
                        if missing_previous && state.may_retry_full && state.output.is_empty() {
                            state.may_retry_full = false;
                            let wait = state.scheduler.start_measured().await;
                            state.queue.push_back(Ok(StreamEvent::AdmissionMetrics { queue_wait_ms: 0, pacing_wait_ms: crate::client::duration_ms(wait) }));
                            let full = create_event(&state.request, None);
                            let encoded = full.to_string();
                            state.queue.push_back(Ok(StreamEvent::RequestMetrics {
                                transport: "websocket", request_bytes: encoded.len(), request_chars: encoded.chars().count(), retries: 1,
                                headers_ms: crate::client::duration_ms(state.started.elapsed()),
                            }));
                            if state.socket.as_mut().unwrap().send(Message::Text(encoded.into())).await.is_err() {
                                state.fail("Responses WebSocket full-history recovery failed");
                            }
                            continue;
                        }

                        match state.parser.parse(&text) {
                            Ok(events) => {
                                for mut event in events {
                                    if let StreamEvent::Usage(usage) = &event {
                                        state.current_usage = *usage;
                                        let mut total = state.completed_usage;
                                        total.accumulate(*usage);
                                        event = StreamEvent::Usage(total);
                                    }
                                    if let StreamEvent::Done { stop_reason } = &event
                                        && (!state.accepted.is_empty() || !state.submitted.is_empty())
                                        && (stop_reason.is_none() || stop_reason.as_deref() == Some("steered"))
                                    {
                                        state.completed_usage.accumulate(state.current_usage);
                                        state.current_usage = crate::Usage::default();
                                        state.held_done = Some(StreamEvent::Done { stop_reason: None });
                                        continue;
                                    }
                                    match &event {
                                        StreamEvent::NativeResponseItem(raw) => {
                                            if let Ok(item) = serde_json::from_str(raw) { state.output.push(item); }
                                        }
                                        StreamEvent::ResponseId(id) => state.response_id = Some(id.clone()),
                                        StreamEvent::Done { stop_reason: None } => state.finish(true),
                                        StreamEvent::Done { .. } | StreamEvent::ProviderError { .. } => state.finish(false),
                                        _ => {},
                                    }
                                    if matches!(event, StreamEvent::TextDelta(_) | StreamEvent::ReasoningDelta(_) | StreamEvent::ToolUseStart { .. }) {
                                        state.may_retry_full = false;
                                    }
                                    state.queue.push_back(Ok(event));
                                }
                            }
                            Err(_) => state.fail("Invalid Responses WebSocket event"),
                        }
                    }
                    Ok(Some(Ok(Message::Ping(data)))) => {
                        if state.socket.as_mut().unwrap().send(Message::Pong(data)).await.is_err() {
                            state.fail_transport("Responses WebSocket ping failed");
                        }
                    }
                    Ok(Some(Ok(Message::Pong(_)))) => {},
                    Err(_) => state.fail_transport("Responses WebSocket stalled without response events; request was not replayed"),
                    _ => state.fail_transport("Responses WebSocket interrupted before completion; request was not replayed"),
                }
                }
            },
        ))))
    }
}

struct Active {
    started: Instant,
    scheduler: Arc<crate::scheduler::Scheduler>,
    lifecycle: Arc<AtomicBool>,
    socket: Option<Socket>,
    pool: Pool,
    key: String,
    fingerprint: u64,
    parser: responses::StreamParser,
    queue: VecDeque<Result<StreamEvent, ClientError>>,
    request: Value,
    output: Vec<Value>,
    response_id: Option<String>,
    ended: bool,
    may_retry_full: bool,
    progress_deadline: tokio::time::Instant,
    progress_timeout: Duration,
    controls: Arc<Mutex<HashMap<String, mpsc::Sender<Submission>>>>,
    control_tx: mpsc::Sender<Submission>,
    control_rx: mpsc::Receiver<Submission>,
    submitted: VecDeque<Submission>,
    unsent: VecDeque<Submission>,
    accepted: VecDeque<AcceptedSteer>,
    current_response: Option<String>,
    held_done: Option<StreamEvent>,
    completed_usage: crate::Usage,
    current_usage: crate::Usage,
}
impl Active {
    fn unregister(&self) {
        let mut controls = self.controls.lock().unwrap();
        if controls
            .get(&self.key)
            .is_some_and(|sender| sender.same_channel(&self.control_tx))
        {
            controls.remove(&self.key);
        }
    }
    async fn send_queued(&mut self) {
        let Some(id) = self.current_response.as_ref() else {
            return;
        };
        while let Some(command) = self.unsent.pop_front() {
            let event =
                json!({"type":"response.steer","previous_response_id":id,"input":command.input});
            self.submitted.push_back(command);
            if self
                .socket
                .as_mut()
                .unwrap()
                .send(Message::Text(event.to_string().into()))
                .await
                .is_err()
            {
                self.fail("Responses steering send failed; delivery status unknown");
                break;
            }
        }
    }
    async fn steering_event(&mut self, raw: &Value) -> bool {
        match raw["type"].as_str().unwrap_or_default() {
            "response.created" => {
                self.current_response = raw["response"]["id"].as_str().map(str::to_owned);
                if self.held_done.take().is_some() || !self.accepted.is_empty() {
                    self.parser = responses::StreamParser::new();
                    while let Some(steer) = self.accepted.pop_front() {
                        let item = json!({"type":"message","role":"user","content":[{"type":"input_text","text":steer.input}]});
                        self.output.push(item.clone());
                        self.queue
                            .push_back(Ok(StreamEvent::NativeResponseItem(item.to_string())));
                        self.queue.push_back(Ok(StreamEvent::SteeringApplied {
                            id: steer.id,
                            input: steer.input,
                        }));
                    }
                }
                self.send_queued().await;
                true
            }
            "response.steer.accepted" => {
                if let Some(command) = self.submitted.pop_front() {
                    let id = raw["steer"]["id"].as_str().unwrap_or_default().to_owned();
                    let _ = command
                        .ack
                        .send(crate::SteerResult::Accepted { id: id.clone() });
                    self.queue.push_back(Ok(StreamEvent::SteeringAccepted {
                        id: id.clone(),
                        input: command.input.clone(),
                    }));
                    self.accepted.push_back(AcceptedSteer {
                        id,
                        input: command.input,
                    });
                }
                true
            }
            "response.steer.failed" => {
                let id = raw["steer"]["id"].as_str().unwrap_or_default().to_owned();
                let message = raw["error"]["message"]
                    .as_str()
                    .or_else(|| raw["steer"]["error"]["message"].as_str())
                    .unwrap_or("Steering rejected")
                    .to_owned();
                let input = if let Some(at) = self.accepted.iter().position(|steer| steer.id == id)
                {
                    self.accepted.remove(at).unwrap().input
                } else if let Some(command) = self.submitted.pop_front() {
                    let _ = command.ack.send(crate::SteerResult::Rejected {
                        message: message.clone(),
                    });
                    command.input
                } else {
                    raw["steer"]["input"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                };
                self.queue
                    .push_back(Ok(StreamEvent::SteeringFailed { id, input, message }));
                if self.accepted.is_empty()
                    && self.submitted.is_empty()
                    && let Some(done) = self.held_done.take()
                {
                    self.queue.push_back(Ok(done));
                    self.finish(true);
                }
                true
            }
            "response.steer.pending" => {
                // The original response requires tool output. Keep queued steering
                // with this exact connection; the next create inherits it server-side.
                if let Some(done) = self.held_done.take() {
                    self.queue.push_back(Ok(done));
                    self.finish(true);
                }
                true
            }
            _ => false,
        }
    }

    fn fail(&mut self, message: &str) {
        self.fail_with(message, ClientError::Parse(message.to_string()));
    }
    fn fail_transport(&mut self, message: &str) {
        // 先报告可分类的传输错误，再通知未应用的追加指令；否则上层会误判为明确拒绝。
        // 输入仍由追加指令日志保留，连接关闭后只能带历史继续，不能重放原生请求。
        self.queue
            .push_back(Err(ClientError::StreamInterrupted(message.to_string())));
        self.finish(false);
    }
    fn fail_with(&mut self, message: &str, error: ClientError) {
        for steer in self.accepted.drain(..) {
            self.queue.push_back(Ok(StreamEvent::SteeringFailed {
                id: steer.id,
                input: steer.input,
                message: message.to_owned(),
            }));
        }
        self.finish(false);
        self.queue.push_back(Err(error));
    }
    fn finish(&mut self, reusable: bool) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.unregister();
        for command in self.unsent.drain(..) {
            let _ = command.ack.send(crate::SteerResult::Unavailable);
        }
        while let Ok(command) = self.control_rx.try_recv() {
            let _ = command.ack.send(crate::SteerResult::Unavailable);
        }

        let Some(socket) = self.socket.take() else {
            return;
        };
        if !reusable || self.lifecycle.load(Ordering::SeqCst) {
            for steer in self.accepted.drain(..) {
                self.queue.push_back(Ok(StreamEvent::SteeringFailed {
                    id: steer.id,
                    input: steer.input,
                    message: "Steering response ended before the update was applied".into(),
                }));
            }
            return;
        }
        let previous = self.response_id.take().map(|id| {
            let mut input = self.request["input"].as_array().unwrap().clone();
            input.append(&mut self.output);
            Previous {
                id,
                settings: settings(&self.request),
                input,
            }
        });
        let mut pool = self.pool.lock().expect("Responses pool poisoned");
        // Retirement and insertion are synchronized by this same pool lock.
        // A forget between the earlier check and lock acquisition must win.
        if self.lifecycle.load(Ordering::SeqCst) {
            return;
        }
        if pool.len() >= MAX_IDLE
            && let Some(oldest) = pool
                .iter()
                .filter(|(_, v)| v.steering.is_empty())
                .min_by_key(|(_, v)| v.since)
                .map(|(k, _)| k.clone())
        {
            pool.remove(&oldest);
        }
        if pool.len() >= MAX_IDLE {
            // Never silently evict accepted input awaiting tool results.
            for steer in self.accepted.drain(..) {
                self.queue.push_back(Ok(StreamEvent::SteeringFailed { id: steer.id, input: steer.input, message: "Steering connection capacity reached; recover accepted input from the journal".into() }));
            }
            return;
        }
        pool.insert(
            self.key.clone(),
            Idle {
                socket,
                fingerprint: self.fingerprint,
                previous,
                since: Instant::now(),
                steering: std::mem::take(&mut self.accepted),
                _lifecycle: self.lifecycle.clone(),
            },
        );
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.unregister();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(session: &str) -> ChatRequest {
        let mut req = ChatRequest::new("m", "sys", crate::CachePolicy::Off);
        req.responses_options.transport = crate::ResponsesTransport::WebSocket;
        req.responses_options.session_id = Some(session.into());
        req.push(crate::ChatTurn::user("hello"));
        req
    }

    /// 测试服务端读下一帧**数据**。
    ///
    /// 复用池中 socket 前客户端会先发一个活性探测 Ping（`socket_is_alive`），所以只关心请求
    /// 的测试服务端必须跳过控制帧（以及库为这个 Ping 自动排队的 Pong）。
    async fn next_text(ws: &mut WebSocketStream<TcpStream>) -> Message {
        loop {
            let frame = ws.next().await.unwrap().unwrap();
            if frame.is_text() {
                return frame;
            }
        }
    }

    async fn next_json(ws: &mut WebSocketStream<TcpStream>) -> Value {
        serde_json::from_str(next_text(ws).await.to_text().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn closed_idle_socket_is_replaced_before_the_next_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        // Counted so a failure says whether the client opened a second connection at all: one
        // accept means it reused the socket the server had already closed.
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_in_server = accepted.clone();
        let server = tokio::spawn(async move {
            let mut closed_tx = Some(closed_tx);
            for index in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                accepted_in_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let request = ws.next().await.unwrap().unwrap();
                assert!(request.is_text());
                ws.send(Message::Text(
                    json!({"type":"response.completed","response":{"id":format!("r{index}"),"output":[]}})
                        .to_string().into(),
                )).await.unwrap();
                if index == 0 {
                    ws.send(Message::Ping(b"before-close".to_vec().into()))
                        .await
                        .unwrap();
                    ws.close(None).await.unwrap();
                    let _ = closed_tx.take().unwrap().send(());
                }
            }
        });
        let sessions = Sessions::default();
        let scheduler = Arc::new(crate::scheduler::Scheduler::new(Default::default()));
        let endpoint = format!("http://{address}/responses");
        let req = request("closed-idle");
        let first = sessions
            .stream(&req, &endpoint, "test", None, false, None, &scheduler)
            .await
            .unwrap()
            .unwrap();
        let first_events = first.collect::<Vec<_>>().await;
        assert!(
            first_events
                .iter()
                .any(|event| matches!(event, Ok(StreamEvent::Done { .. })))
        );
        closed_rx.await.unwrap();
        let second = sessions
            .stream(&req, &endpoint, "test", None, false, None, &scheduler)
            .await
            .unwrap()
            .unwrap();
        let second_events =
            tokio::time::timeout(Duration::from_secs(2), second.collect::<Vec<_>>())
                .await
                .unwrap();
        let connections = accepted.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            second_events
                .iter()
                .any(|event| matches!(event, Ok(StreamEvent::Done { .. }))),
            "second request produced no Done; connections accepted: {connections}; events: {second_events:?}"
        );
        assert!(
            second_events.iter().all(Result::is_ok),
            "second request reported an error; connections accepted: {connections}; events: {second_events:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn liveness_probe_rejects_a_silent_peer_and_accepts_a_responding_one() {
        // The probe is what makes reuse safe: it *waits* for an answer instead of hoping the
        // peer's Close frame already arrived. A closed peer never answers, so reuse is refused
        // regardless of timing — the race the whole-suite run used to lose about 1 time in 4.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 1) a peer that reads the probe and then goes away without answering.
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let _ = ws.next().await;
            ws.close(None).await.ok();
            // 2) a healthy peer: keep reading so the queued Pong is flushed.
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(frame)) = ws.next().await {
                if frame.is_close() {
                    break;
                }
            }
        });
        let url = format!("ws://{address}/responses");
        let mut closed = tokio_tungstenite::connect_async(&url).await.unwrap().0;
        assert!(
            !socket_is_alive(&mut closed, 1).await,
            "a peer that went away must not be reported alive"
        );
        let mut healthy = tokio_tungstenite::connect_async(&url).await.unwrap().0;
        let started = std::time::Instant::now();
        assert!(
            socket_is_alive(&mut healthy, 2).await,
            "a peer that answers the probe is alive"
        );
        eprintln!(
            "liveness probe on a healthy peer: {:.2}ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
        server.abort();
    }

    #[tokio::test]
    async fn idle_ping_does_not_discard_a_healthy_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (ping_tx, ping_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().is_text());
            ws.send(Message::Text(
                json!({"type":"response.completed","response":{"id":"r1","output":[]}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Ping(b"keepalive".to_vec().into()))
                .await
                .unwrap();
            let _ = ping_tx.send(());
            let second = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let frame = ws.next().await.unwrap().unwrap();
                    if frame.is_text() {
                        break frame;
                    }
                }
            })
            .await
            .unwrap();
            assert!(second.is_text());
            ws.send(Message::Text(
                json!({"type":"response.completed","response":{"id":"r2","output":[]}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });
        let sessions = Sessions::default();
        let scheduler = Arc::new(crate::scheduler::Scheduler::new(Default::default()));
        let endpoint = format!("http://{address}/responses");
        let req = request("idle-ping");
        let first = sessions
            .stream(&req, &endpoint, "test", None, false, None, &scheduler)
            .await
            .unwrap()
            .unwrap();
        let first_events = first.collect::<Vec<_>>().await;
        assert!(
            first_events
                .iter()
                .any(|event| matches!(event, Ok(StreamEvent::Done { .. })))
        );
        ping_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let second = tokio::time::timeout(
            Duration::from_secs(2),
            sessions.stream(&req, &endpoint, "test", None, false, None, &scheduler),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        let second_events =
            tokio::time::timeout(Duration::from_secs(2), second.collect::<Vec<_>>())
                .await
                .unwrap();
        assert!(
            second_events
                .iter()
                .any(|event| matches!(event, Ok(StreamEvent::Done { .. })))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn submitted_socket_close_is_a_transport_interruption_not_a_parse_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap();
            drop(ws);
        });
        let sessions = Sessions::default();
        let endpoint = format!("http://{address}/responses");
        let stream = sessions
            .stream(
                &request("closed"),
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        let events: Vec<_> = stream.collect().await;
        let error = events
            .into_iter()
            .find_map(Result::err)
            .expect("close must fail the stream");
        assert!(
            matches!(error.root_cause(), ClientError::StreamInterrupted(_)),
            "{error}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn control_frames_do_not_keep_a_stalled_response_alive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().is_text());
            for _ in 0..15 {
                if ws
                    .send(Message::Ping(b"keepalive".to_vec().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let sessions = Sessions {
            progress_timeout: Duration::from_millis(100),
            ..Default::default()
        };
        let stream = sessions
            .stream(
                &request("stalled-with-pings"),
                &format!("http://{address}/responses"),
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        let events = tokio::time::timeout(Duration::from_millis(250), stream.collect::<Vec<_>>())
            .await
            .expect("a stalled response must end while keepalive pings continue");
        let error = events.into_iter().find_map(Result::err).unwrap();
        assert!(matches!(
            error.root_cause(),
            ClientError::StreamInterrupted(_)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn response_events_extend_the_progress_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().is_text());
            tokio::time::sleep(Duration::from_millis(75)).await;
            ws.send(Message::Text(
                json!({"type":"response.created","response":{"id":"r1"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(75)).await;
            ws.send(Message::Text(
                json!({"type":"response.completed","response":{"id":"r1","output":[]}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });
        let sessions = Sessions {
            progress_timeout: Duration::from_millis(120),
            ..Default::default()
        };
        let stream = sessions
            .stream(
                &request("slow-with-progress"),
                &format!("http://{address}/responses"),
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        let events = tokio::time::timeout(Duration::from_secs(1), stream.collect::<Vec<_>>())
            .await
            .unwrap();
        assert!(events.iter().all(Result::is_ok));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Ok(StreamEvent::Done { .. })))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn forget_session_releases_idle_pending_steering_and_prevents_active_repool() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                ws.next().await.unwrap().unwrap();
                ws.send(Message::Text(
                    json!({"type":"response.completed","response":{"id":"r1","output":[]}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }
        });
        let sessions = Sessions::default();
        let endpoint = format!("http://{address}/responses");
        let req = request("forget");
        let stream = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        let _: Vec<_> = stream.collect().await;
        sessions
            .pool
            .lock()
            .unwrap()
            .get_mut("forget")
            .unwrap()
            .steering
            .push_back(AcceptedSteer {
                id: "s1".into(),
                input: "pending input".into(),
            });
        sessions.forget_session("forget");
        assert!(sessions.pool.lock().unwrap().is_empty());
        assert!(sessions.lifetimes.lock().unwrap().is_empty());
        let stream = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        sessions.forget_session("forget");
        let _: Vec<_> = stream.collect().await;
        assert!(
            sessions.pool.lock().unwrap().is_empty(),
            "retired active streams must never reinsert idle state"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn disabled_steering_keeps_waiting_for_delayed_socket_data() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            ws.send(Message::Text(
                json!({"type":"response.completed","response":{"id":"r1","output":[]}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });
        let sessions = Sessions::default();
        let req = request("disabled");
        let stream = sessions
            .stream(
                &req,
                &format!("http://{address}/responses"),
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(sessions.controls.lock().unwrap().is_empty());
        assert_eq!(
            sessions.steer("disabled", "update").await.unwrap(),
            crate::SteerResult::Unavailable
        );
        let events = tokio::time::timeout(Duration::from_secs(1), stream.collect::<Vec<_>>())
            .await
            .unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Ok(StreamEvent::Done { .. })))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn steering_waits_for_successor_and_preserves_input_and_total_usage() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(
                json!({"type":"response.created","response":{"id":"r1"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let steer: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(
                steer,
                json!({"type":"response.steer","previous_response_id":"r1","input":"keep it small"})
            );
            for event in [
                json!({"type":"response.steer.accepted","steer":{"id":"s1","previous_response_id":"r1"}}),
                json!({"type":"response.incomplete","response":{"id":"r1","incomplete_details":{"reason":"steered"},"output":[],"usage":{"input_tokens":10,"output_tokens":2}}}),
                json!({"type":"response.created","response":{"id":"r2"}}),
                json!({"type":"response.output_text.delta","delta":"updated"}),
                json!({"type":"response.completed","response":{"id":"r2","output":[{"type":"message","id":"m2","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"updated"}]}],"usage":{"input_tokens":20,"output_tokens":3}}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let sessions = Sessions::default();
        let mut req = request("steer");
        req.responses_options.steering = true;
        let stream = sessions
            .stream(
                &req,
                &format!("http://{address}/responses"),
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        let consumer = tokio::spawn(async move { stream.collect::<Vec<_>>().await });
        assert_eq!(
            sessions.steer("steer", "keep it small").await.unwrap(),
            crate::SteerResult::Accepted { id: "s1".into() }
        );
        let events = consumer
            .await
            .unwrap()
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, StreamEvent::Done { .. }))
                .count(),
            1
        );
        assert!(events.iter().any(
            |e| matches!(e, StreamEvent::SteeringApplied { input, .. } if input == "keep it small")
        ));
        let native: Vec<Value> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::NativeResponseItem(raw) => serde_json::from_str(raw).ok(),
                _ => None,
            })
            .collect();
        assert_eq!(native[0]["role"], "user");
        assert_eq!(native[0]["content"][0]["text"], "keep it small");
        assert_eq!(native[1]["phase"], "final_answer");
        let usage = events
            .iter()
            .rev()
            .find_map(|event| match event {
                StreamEvent::Usage(usage) => Some(usage),
                _ => None,
            })
            .unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (30, 5));
        assert_eq!(
            sessions.steer("steer", "too late").await.unwrap(),
            crate::SteerResult::Unavailable
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn steering_pending_tools_reuses_socket_without_resending_user_input() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let tool = json!({"type":"function_call","id":"fc1","call_id":"c1","name":"Read","arguments":"{}"});
        let server_tool = tool.clone();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(
                json!({"type":"response.created","response":{"id":"r1"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.next().await.unwrap().unwrap();
            for event in [
                json!({"type":"response.steer.accepted","steer":{"id":"s1","previous_response_id":"r1"}}),
                json!({"type":"response.completed","response":{"id":"r1","output":[server_tool]}}),
                json!({"type":"response.steer.pending","steer":{"id":"s1","previous_response_id":"r1"},"required_input":[{"type":"function_call_output","call_id":"c1"}]}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
            let resumed: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(resumed["previous_response_id"], "r1");
            assert_eq!(resumed["input"].as_array().unwrap().len(), 1);
            assert_eq!(resumed["input"][0]["type"], "function_call_output");
            for event in [
                json!({"type":"response.created","response":{"id":"r2"}}),
                json!({"type":"response.completed","response":{"id":"r2","output":[]}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let sessions = Sessions::default();
        let endpoint = format!("http://{address}/responses");
        let mut req = request("steer");
        req.responses_options.steering = true;
        let stream = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        let consumer = tokio::spawn(async move { stream.collect::<Vec<_>>().await });
        assert!(matches!(
            sessions.steer("steer", "keep it small").await.unwrap(),
            crate::SteerResult::Accepted { .. }
        ));
        let first = consumer
            .await
            .unwrap()
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            !first
                .iter()
                .any(|event| matches!(event, StreamEvent::SteeringApplied { .. }))
        );
        req.push(crate::ChatTurn {
            role: crate::ChatRole::Assistant,
            blocks: vec![crate::ChatBlock::NativeResponse(tool.to_string().into())],
        });
        req.push(crate::ChatTurn::tool_results(vec![
            crate::ChatBlock::ToolResult {
                call_id: "c1".into(),
                content: "ok".into(),
                is_error: false,
            },
        ]));
        let events = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().any(
            |event| matches!(event, Ok(StreamEvent::SteeringApplied { id, .. }) if id == "s1")
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejected_steering_returns_safe_rejection_and_keeps_original_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(
                json!({"type":"response.created","response":{"id":"r1"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.next().await.unwrap().unwrap();
            for event in [
                json!({"type":"response.steer.failed","steer":{"id":"s1","input":"update","previous_response_id":"r1"},"error":{"code":"steering_not_supported","message":"unsupported"}}),
                json!({"type":"response.completed","response":{"id":"r1","output":[]}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let sessions = Sessions::default();
        let mut req = request("steer");
        req.responses_options.steering = true;
        let stream = sessions
            .stream(
                &req,
                &format!("http://{address}/responses"),
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        let consumer = tokio::spawn(async move { stream.collect::<Vec<_>>().await });
        assert_eq!(
            sessions.steer("steer", "update").await.unwrap(),
            crate::SteerResult::Rejected {
                message: "unsupported".into()
            }
        );
        let events = consumer
            .await
            .unwrap()
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            events.iter().any(
                |e| matches!(e, StreamEvent::SteeringFailed { input, .. } if input == "update")
            )
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::Done { stop_reason: None }))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn accepted_steering_disconnect_is_reported_without_replay() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(
                json!({"type":"response.created","response":{"id":"r1"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(json!({"type":"response.steer.accepted","steer":{"id":"s1","previous_response_id":"r1"}}).to_string().into())).await.unwrap();
            ws.close(None).await.unwrap();
        });
        let sessions = Sessions::default();
        let mut req = request("steer");
        req.responses_options.steering = true;
        let stream = sessions
            .stream(
                &req,
                &format!("http://{address}/responses"),
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        let consumer = tokio::spawn(async move { stream.collect::<Vec<_>>().await });
        assert!(matches!(
            sessions.steer("steer", "update").await.unwrap(),
            crate::SteerResult::Accepted { .. }
        ));
        let events = consumer.await.unwrap();
        assert!(events.iter().any(|e| matches!(e, Ok(StreamEvent::SteeringFailed { id, input, .. }) if id == "s1" && input == "update")));
        let failure = events.iter().position(Result::is_err).unwrap();
        let notification = events
            .iter()
            .position(|event| matches!(event, Ok(StreamEvent::SteeringFailed { .. })))
            .unwrap();
        assert!(
            failure < notification,
            "传输错误必须先于追加指令失败通知，避免被误判为明确拒绝: {events:?}"
        );
        assert!(matches!(
            &events[failure],
            Err(ClientError::StreamInterrupted(_))
        ));
        assert!(sessions.pool.lock().unwrap().is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn steering_is_unavailable_without_explicit_capability_and_after_drop() {
        let sessions = Sessions::default();
        assert_eq!(
            sessions.steer("missing", "update").await.unwrap(),
            crate::SteerResult::Unavailable
        );
        assert!(matches!(
            sessions.steer("missing", "").await.unwrap(),
            crate::SteerResult::Rejected { .. }
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap();
        });
        let mut req = request("steer");
        req.responses_options.steering = true;
        let stream = sessions
            .stream(
                &req,
                &format!("http://{address}/responses"),
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        drop(stream);
        assert_eq!(
            sessions.steer("steer", "update").await.unwrap(),
            crate::SteerResult::Unavailable
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socket_reused_with_incremental_native_history() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let native = json!({"type":"message","id":"msg_1","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"working"}]});
        let server_item = native.clone();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let first: Value = next_json(&mut ws).await;
            assert!(first.get("previous_response_id").is_none());
            ws.send(Message::Text(json!({"type":"response.completed","response":{"id":"resp_1","output":[server_item]}}).to_string().into())).await.unwrap();
            let second: Value = next_json(&mut ws).await;
            assert_eq!(second["previous_response_id"], "resp_1");
            assert_eq!(second["input"].as_array().unwrap().len(), 1);
            ws.send(Message::Text(
                json!({"type":"response.completed","response":{"id":"resp_2","output":[]}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });
        let sessions = Sessions::default();
        let endpoint = format!("http://{address}/responses");
        let mut req = request("one");
        let events: Vec<_> = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        assert!(events.iter().all(Result::is_ok));
        req.push(crate::ChatTurn {
            role: crate::ChatRole::Assistant,
            blocks: vec![
                crate::ChatBlock::Text("working".into()),
                crate::ChatBlock::NativeResponse(native.to_string().into()),
            ],
        });
        req.push(crate::ChatTurn::user("continue"));
        let events: Vec<_> = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        assert!(events.iter().all(Result::is_ok));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dropped_active_stream_is_not_cached_or_replayed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap();
            // A new independent connection must be used after cancellation.
            let (tcp2, _) = listener.accept().await.unwrap();
            let mut ws2 = tokio_tungstenite::accept_async(tcp2).await.unwrap();
            let event: Value =
                serde_json::from_str(ws2.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert!(event.get("previous_response_id").is_none());
            ws2.send(Message::Text(
                json!({"type":"response.completed","response":{"id":"resp_2","output":[]}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });
        let sessions = Sessions::default();
        let req = request("one");
        let endpoint = format!("http://{address}/responses");
        let stream = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap();
        drop(stream);
        assert!(sessions.pool.lock().unwrap().is_empty());
        let events: Vec<_> = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        assert!(events.iter().all(Result::is_ok));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn failed_handshake_allows_http_fallback_without_submitting_generation() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            tcp.write_all(b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let result = Sessions::default()
            .stream(
                &request("one"),
                &format!("http://{address}/responses"),
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap();
        assert!(result.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn missing_previous_response_retries_once_with_full_history() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            next_text(&mut ws).await;
            ws.send(Message::Text(
                json!({"type":"response.completed","response":{"id":"resp_1","output":[]}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let delta: Value = next_json(&mut ws).await;
            assert_eq!(delta["previous_response_id"], "resp_1");
            ws.send(Message::Text(json!({"type":"error","error":{"code":"previous_response_not_found","message":"expired"}}).to_string().into())).await.unwrap();
            let full: Value = next_json(&mut ws).await;
            assert!(full.get("previous_response_id").is_none());
            assert_eq!(full["input"].as_array().unwrap().len(), 2);
            ws.send(Message::Text(
                json!({"type":"response.completed","response":{"id":"resp_2","output":[]}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });
        let sessions = Sessions::default();
        let endpoint = format!("http://{address}/responses");
        let mut req = request("one");
        let _: Vec<_> = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        req.push(crate::ChatTurn::user("continue"));
        let events: Vec<_> = sessions
            .stream(
                &req,
                &endpoint,
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        assert!(events.iter().all(Result::is_ok));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Ok(StreamEvent::ProviderError { .. })))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn websocket_expiry_discards_cached_connection_and_reconnects_with_full_history() {
        for partial in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                ws.next().await.unwrap().unwrap();
                ws.send(Message::Text(
                    json!({"type":"response.completed","response":{"id":"r1","output":[]}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                let second: Value = next_json(&mut ws).await;
                assert_eq!(second["previous_response_id"], "r1");
                if partial {
                    ws.send(Message::Text(
                        json!({"type":"response.output_text.delta","delta":"partial answer"})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
                ws.send(Message::Text(json!({"type":"error","status":400,"error":{
                    "type":"invalid_request_error","code":"websocket_connection_limit_reached",
                    "message":"Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue."
                }}).to_string().into())).await.unwrap();
                // The caller must continue on a fresh connection, never reuse r1 there.
                let (tcp, _) = listener.accept().await.unwrap();
                let mut fresh = tokio_tungstenite::accept_async(tcp).await.unwrap();
                let resumed: Value =
                    serde_json::from_str(fresh.next().await.unwrap().unwrap().to_text().unwrap())
                        .unwrap();
                assert!(resumed.get("previous_response_id").is_none());
                assert_eq!(resumed["input"].as_array().unwrap().len(), 3);
                ws.close(None).await.ok();
                fresh
                    .send(Message::Text(
                        json!({"type":"response.completed","response":{"id":"r2","output":[]}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            });
            let sessions = Sessions::default();
            let scheduler = Arc::new(crate::scheduler::Scheduler::new(Default::default()));
            let mut req = request("expires");
            let first: Vec<_> = sessions
                .stream(&req, &endpoint, "test", None, false, None, &scheduler)
                .await
                .unwrap()
                .unwrap()
                .collect()
                .await;
            assert!(first.iter().all(Result::is_ok));
            req.push(crate::ChatTurn::user("next question"));
            let expired: Vec<_> = sessions
                .stream(&req, &endpoint, "test", None, false, None, &scheduler)
                .await
                .unwrap()
                .unwrap()
                .collect()
                .await;
            assert!(expired.iter().any(|event| matches!(event, Err(ClientError::StreamInterrupted(message)) if message.contains("websocket_connection_limit_reached"))), "{expired:?}");
            assert_eq!(expired.iter().filter(|event| matches!(event, Ok(StreamEvent::TextDelta(text)) if text == "partial answer")).count(), usize::from(partial));
            assert!(sessions.pool.lock().unwrap().is_empty());
            req.push(crate::ChatTurn::user("continue"));
            let resumed = sessions
                .stream(&req, &endpoint, "test", None, false, None, &scheduler)
                .await
                .unwrap()
                .unwrap();
            let resumed: Vec<_> = tokio::time::timeout(Duration::from_secs(2), resumed.collect())
                .await
                .unwrap();
            assert!(resumed.iter().all(Result::is_ok));
            assert!(
                resumed
                    .iter()
                    .any(|event| matches!(event, Ok(StreamEvent::Done { .. })))
            );
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn generation_error_is_reported_without_retry_or_pooling() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(
                json!({"type":"error","error":{"code":"invalid_request","message":"bad tool"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });
        let sessions = Sessions::default();
        let events: Vec<_> = sessions
            .stream(
                &request("one"),
                &format!("http://{address}/responses"),
                "test",
                None,
                false,
                None,
                &Arc::new(crate::scheduler::Scheduler::new(Default::default())),
            )
            .await
            .unwrap()
            .unwrap()
            .collect()
            .await;
        assert!(events.iter().any(|event| matches!(event, Ok(StreamEvent::ProviderError { kind, .. }) if kind == "invalid_request")));
        assert!(sessions.pool.lock().unwrap().is_empty());
        server.await.unwrap();
    }

    #[test]
    fn incremental_request_requires_exact_settings_and_history_prefix() {
        let previous = Previous {
            id: "r1".into(),
            settings: json!({"model":"m","stream":true}),
            input: vec![json!({"type":"message","id":"1"})],
        };
        let full = json!({"model":"m","stream":true,"input":[{"type":"message","id":"1"},{"type":"function_call_output","output":"ok"}]});
        let event = create_event(&full, Some(&previous));
        assert_eq!(event["previous_response_id"], "r1");
        assert_eq!(event["input"].as_array().unwrap().len(), 1);
        assert!(event.get("stream").is_none());
        let mut changed = full.clone();
        changed["model"] = json!("other");
        assert!(
            create_event(&changed, Some(&previous))
                .get("previous_response_id")
                .is_none()
        );
        changed = full;
        changed["input"][0]["id"] = json!("compacted");
        assert!(
            create_event(&changed, Some(&previous))
                .get("previous_response_id")
                .is_none()
        );
    }
}
