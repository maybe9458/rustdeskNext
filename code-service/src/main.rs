use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const DEFAULT_BIND: &str = "0.0.0.0:8080";
const DEFAULT_TTL_SECS: u64 = 300;
const MIN_TTL_SECS: u64 = 60;
const MAX_TTL_SECS: u64 = 900;
const EXPIRED_GRACE_SECS: u64 = 300;
const MAX_BODY_BYTES: u64 = 8192;
const MAX_CODES: usize = 10_000;
const MAX_DEVICE_ID_LEN: usize = 128;
const MAX_PUBLIC_KEY_LEN: usize = 4096;
const REQUEST_LIMIT_PER_MINUTE: u32 = 60;
const CODE_LIMIT_PER_MINUTE: u32 = 10;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const RATE_ENTRY_LIMIT: usize = 4096;

#[derive(Debug, Deserialize)]
struct RegisterRequest {
    device_id: String,
    public_key: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default = "default_one_time")]
    one_time: bool,
}

fn default_one_time() -> bool {
    true
}

#[derive(Debug, Serialize)]
struct RegisterResponse {
    code: String,
    expires_at: u64,
}

#[derive(Debug, Serialize)]
struct ResolveResponse {
    device_id: String,
    public_key: String,
    expires_at: u64,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: &'static str,
    message: String,
}

#[derive(Debug, Clone)]
struct Entry {
    device_id: String,
    public_key: String,
    expires_at: u64,
    one_time: bool,
}

struct Bucket {
    started: Instant,
    count: u32,
}

#[derive(Default)]
struct State {
    codes: HashMap<String, Entry>,
    device_codes: HashMap<String, String>,
    ip_buckets: HashMap<IpAddr, Bucket>,
    code_buckets: HashMap<String, Bucket>,
}

#[derive(Debug)]
struct ApiError {
    status: u16,
    kind: &'static str,
    message: String,
}

type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    fn new(status: u16, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            kind,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "invalid_request", message)
    }

    fn unauthorized() -> Self {
        Self::new(401, "unauthorized", "Invalid or missing bearer token")
    }

    fn code_not_found() -> Self {
        Self::new(404, "code_not_found", "Code not found")
    }

    fn code_expired() -> Self {
        Self::new(410, "code_expired", "Code expired")
    }

    fn invalid_code() -> Self {
        Self::new(422, "invalid_code", "Code must be exactly 8 digits")
    }

    fn rate_limited() -> Self {
        Self::new(
            429,
            "rate_limited",
            "Too many requests, please try again later",
        )
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self::new(503, "service_unavailable", message)
    }

    fn internal() -> Self {
        Self::new(500, "service_error", "Internal server error")
    }
}

fn main() {
    let bind = std::env::var("CODE_SERVICE_BIND").unwrap_or_else(|_| DEFAULT_BIND.to_owned());
    let token = std::env::var("CODE_SERVICE_TOKEN").unwrap_or_default();
    let server = match Server::http(&bind) {
        Ok(server) => server,
        Err(err) => {
            eprintln!("failed to bind {bind}: {err}");
            std::process::exit(1);
        }
    };
    println!(
        "rustdeskNext code service listening on {bind}; auth={}",
        if token.is_empty() { "off" } else { "on" }
    );
    let state = Arc::new(Mutex::new(State::default()));
    for request in server.incoming_requests() {
        handle(request, &state, &token);
    }
}

fn handle(request: Request, state: &Mutex<State>, token: &str) {
    let path = request
        .url()
        .split('?')
        .next()
        .unwrap_or_default()
        .to_owned();
    if path == "/healthz" {
        respond_json(request, 200, &serde_json::json!({"status": "ok"}));
        return;
    }
    if !authorized(&request, token) {
        respond_error(request, ApiError::unauthorized());
        return;
    }
    let ip = request.remote_addr().map(|addr| addr.ip());

    if path == "/v1/codes" {
        if request.method() != &Method::Post {
            respond_method_not_allowed(request);
            return;
        }
        handle_register(request, state, ip);
        return;
    }

    if let Some(code) = path.strip_prefix("/v1/codes/") {
        if !valid_code(code) {
            respond_error(request, ApiError::invalid_code());
            return;
        }
        if request.method() == &Method::Get {
            handle_resolve(request, state, ip, code);
            return;
        }
        if request.method() == &Method::Delete {
            handle_revoke(request, state, ip, code);
            return;
        }
        respond_method_not_allowed(request);
        return;
    }

    respond_error(request, ApiError::new(404, "not_found", "Unknown endpoint"));
}

fn handle_register(mut request: Request, state: &Mutex<State>, ip: Option<IpAddr>) {
    let result = register(&mut request, state, ip);
    match result {
        Ok(response) => respond_json(request, 201, &response),
        Err(err) => respond_error(request, err),
    }
}

fn register(
    request: &mut Request,
    state: &Mutex<State>,
    ip: Option<IpAddr>,
) -> ApiResult<RegisterResponse> {
    let body = read_body(request)?;
    let input: RegisterRequest =
        serde_json::from_slice(&body).map_err(|_| ApiError::bad_request("Invalid JSON body"))?;
    let device_id = input.device_id.trim();
    if !valid_device_id(device_id) {
        return Err(ApiError::bad_request("Invalid device_id"));
    }
    let public_key = input.public_key.trim();
    if public_key.is_empty() || public_key.len() > MAX_PUBLIC_KEY_LEN {
        return Err(ApiError::bad_request("Invalid public_key"));
    }
    let ttl_secs = match input.ttl_secs {
        None => DEFAULT_TTL_SECS,
        Some(ttl) if (MIN_TTL_SECS..=MAX_TTL_SECS).contains(&ttl) => ttl,
        Some(_) => {
            return Err(ApiError::bad_request(format!(
                "ttl_secs must be between {MIN_TTL_SECS} and {MAX_TTL_SECS}"
            )))
        }
    };

    let mut state = lock_state(state)?;
    let now = now_epoch();
    state.cleanup(now);
    if let Some(ip) = ip {
        if !state.allow_ip(ip) {
            return Err(ApiError::rate_limited());
        }
    }
    if state.codes.len() >= MAX_CODES && !state.device_codes.contains_key(device_id) {
        return Err(ApiError::unavailable("Code store is full"));
    }
    if let Some(old_code) = state.device_codes.remove(device_id) {
        state.codes.remove(&old_code);
    }
    let code = state.generate_code().map_err(|_| ApiError::internal())?;
    let expires_at = now.saturating_add(ttl_secs);
    state.codes.insert(
        code.clone(),
        Entry {
            device_id: device_id.to_owned(),
            public_key: public_key.to_owned(),
            expires_at,
            one_time: input.one_time,
        },
    );
    state
        .device_codes
        .insert(device_id.to_owned(), code.clone());
    Ok(RegisterResponse { code, expires_at })
}

fn handle_resolve(request: Request, state: &Mutex<State>, ip: Option<IpAddr>, code: &str) {
    let result = resolve(state, ip, code);
    match result {
        Ok(response) => respond_json(request, 200, &response),
        Err(err) => respond_error(request, err),
    }
}

fn resolve(state: &Mutex<State>, ip: Option<IpAddr>, code: &str) -> ApiResult<ResolveResponse> {
    let mut state = lock_state(state)?;
    let now = now_epoch();
    state.cleanup(now);
    if let Some(ip) = ip {
        if !state.allow_ip(ip) {
            return Err(ApiError::rate_limited());
        }
    }
    if !state.allow_code(code) {
        return Err(ApiError::rate_limited());
    }
    let entry = match state.codes.get(code).cloned() {
        Some(entry) => entry,
        None => return Err(ApiError::code_not_found()),
    };
    if entry.expires_at <= now {
        state.remove_code(code);
        return Err(ApiError::code_expired());
    }
    let response = ResolveResponse {
        device_id: entry.device_id.clone(),
        public_key: entry.public_key.clone(),
        expires_at: entry.expires_at,
    };
    if entry.one_time {
        state.remove_code(code);
    }
    Ok(response)
}

fn handle_revoke(request: Request, state: &Mutex<State>, ip: Option<IpAddr>, code: &str) {
    let result = revoke(state, ip, code);
    match result {
        Ok(()) => respond_empty(request, 204),
        Err(err) => respond_error(request, err),
    }
}

fn revoke(state: &Mutex<State>, ip: Option<IpAddr>, code: &str) -> ApiResult<()> {
    let mut state = lock_state(state)?;
    let now = now_epoch();
    state.cleanup(now);
    if let Some(ip) = ip {
        if !state.allow_ip(ip) {
            return Err(ApiError::rate_limited());
        }
    }
    if state.codes.remove(code).is_none() {
        return Err(ApiError::code_not_found());
    }
    state.remove_device_mapping(code);
    Ok(())
}

impl State {
    fn cleanup(&mut self, now: u64) {
        self.codes
            .retain(|_, entry| entry.expires_at.saturating_add(EXPIRED_GRACE_SECS) > now);
        let codes = &self.codes;
        self.device_codes.retain(|_, code| codes.contains_key(code));
        if self.ip_buckets.len() > RATE_ENTRY_LIMIT {
            let now = Instant::now();
            self.ip_buckets
                .retain(|_, bucket| now.duration_since(bucket.started) < RATE_WINDOW * 10);
        }
        if self.code_buckets.len() > RATE_ENTRY_LIMIT {
            let now = Instant::now();
            self.code_buckets
                .retain(|_, bucket| now.duration_since(bucket.started) < RATE_WINDOW * 10);
        }
    }

    fn remove_code(&mut self, code: &str) {
        if let Some(entry) = self.codes.remove(code) {
            if self
                .device_codes
                .get(&entry.device_id)
                .map(|mapped| mapped == code)
                .unwrap_or(false)
            {
                self.device_codes.remove(&entry.device_id);
            }
        }
    }

    fn remove_device_mapping(&mut self, code: &str) {
        self.device_codes.retain(|_, mapped| mapped != code);
    }

    fn generate_code(&self) -> std::io::Result<String> {
        for _ in 0..32 {
            let code = random_code()?;
            if !self.codes.contains_key(&code) {
                return Ok(code);
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "no code available",
        ))
    }

    fn allow_ip(&mut self, ip: IpAddr) -> bool {
        allow_bucket(
            self.ip_buckets.entry(ip).or_insert_with(new_bucket),
            REQUEST_LIMIT_PER_MINUTE,
        )
    }

    fn allow_code(&mut self, code: &str) -> bool {
        allow_bucket(
            self.code_buckets
                .entry(code.to_owned())
                .or_insert_with(new_bucket),
            CODE_LIMIT_PER_MINUTE,
        )
    }
}

fn new_bucket() -> Bucket {
    Bucket {
        started: Instant::now(),
        count: 0,
    }
}

fn allow_bucket(bucket: &mut Bucket, limit: u32) -> bool {
    let now = Instant::now();
    if now.duration_since(bucket.started) >= RATE_WINDOW {
        bucket.started = now;
        bucket.count = 0;
    }
    if bucket.count >= limit {
        return false;
    }
    bucket.count += 1;
    true
}

fn lock_state(state: &Mutex<State>) -> ApiResult<MutexGuard<'_, State>> {
    state.lock().map_err(|_| ApiError::internal())
}

fn read_body(request: &mut Request) -> ApiResult<Vec<u8>> {
    let mut body = Vec::new();
    request
        .as_reader()
        .take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| ApiError::bad_request("Failed to read request body"))?;
    if body.len() as u64 > MAX_BODY_BYTES {
        return Err(ApiError::new(
            413,
            "invalid_request",
            "Request body too large",
        ));
    }
    Ok(body)
}

fn authorized(request: &Request, token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    let expected = format!("Bearer {token}");
    request.headers().iter().any(|header| {
        header.field.equiv("Authorization") && header.value.as_str() == expected.as_str()
    })
}

fn valid_code(code: &str) -> bool {
    code.len() == 8 && code.bytes().all(|byte| byte.is_ascii_digit())
}

fn valid_device_id(device_id: &str) -> bool {
    !device_id.is_empty()
        && device_id.len() <= MAX_DEVICE_ID_LEN
        && device_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn random_code() -> std::io::Result<String> {
    let mut file = File::open("/dev/urandom")?;
    loop {
        let mut bytes = [0u8; 4];
        file.read_exact(&mut bytes)?;
        let value = u32::from_le_bytes(bytes);
        if value < 4_000_000_000 {
            return Ok(format!("{:08}", value % 100_000_000));
        }
    }
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn respond_method_not_allowed(request: Request) {
    respond_error(
        request,
        ApiError::new(405, "method_not_allowed", "Method not allowed"),
    );
}

fn respond_error(request: Request, error: ApiError) {
    let ApiError {
        status,
        kind,
        message,
    } = error;
    let response = ErrorResponse {
        error: kind,
        message,
    };
    respond_json(request, status, &response);
}

fn respond_json<T: Serialize>(request: Request, status: u16, value: &T) {
    let body = match serde_json::to_string(value) {
        Ok(body) => body,
        Err(_) => {
            respond_empty(request, 500);
            return;
        }
    };
    respond(request, status, body, "application/json");
}

fn respond_empty(request: Request, status: u16) {
    respond(request, status, String::new(), "application/json");
}

fn respond(request: Request, status: u16, body: String, content_type: &str) {
    let mut response = Response::from_string(body).with_status_code(StatusCode(status));
    if let Ok(header) = Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes()) {
        response.add_header(header);
    }
    if let Ok(header) = Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]) {
        response.add_header(header);
    }
    if let Err(err) = request.respond(response) {
        eprintln!("failed to respond: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_eight_ascii_digits() {
        assert!(valid_code("01234567"));
        assert!(!valid_code("1234567"));
        assert!(!valid_code("123456789"));
        assert!(!valid_code("1234567a"));
        assert!(!valid_code("1234 567"));
    }

    #[test]
    fn accepts_rustdesk_device_ids() {
        assert!(valid_device_id("123456789"));
        assert!(valid_device_id("abc-DEF_123"));
        assert!(!valid_device_id(""));
        assert!(!valid_device_id("abc def"));
        assert!(!valid_device_id("abc/def"));
    }

    #[test]
    fn random_codes_are_eight_digits() {
        for _ in 0..16 {
            let code = match random_code() {
                Ok(code) => code,
                Err(err) => panic!("urandom failed: {err}"),
            };
            assert!(valid_code(&code), "{code}");
        }
    }

    #[test]
    fn one_time_resolution_removes_both_indexes() {
        let mut state = State::default();
        state.codes.insert(
            "01234567".to_owned(),
            Entry {
                device_id: "123456789".to_owned(),
                public_key: "pk".to_owned(),
                expires_at: now_epoch() + 60,
                one_time: true,
            },
        );
        state
            .device_codes
            .insert("123456789".to_owned(), "01234567".to_owned());
        state.remove_code("01234567");
        assert!(state.codes.is_empty());
        assert!(state.device_codes.is_empty());
    }

    #[test]
    fn rate_limit_window_resets() {
        let mut bucket = new_bucket();
        for _ in 0..REQUEST_LIMIT_PER_MINUTE {
            assert!(allow_bucket(&mut bucket, REQUEST_LIMIT_PER_MINUTE));
        }
        assert!(!allow_bucket(&mut bucket, REQUEST_LIMIT_PER_MINUTE));
        bucket.started = Instant::now() - RATE_WINDOW - Duration::from_secs(1);
        assert!(allow_bucket(&mut bucket, REQUEST_LIMIT_PER_MINUTE));
    }
}
