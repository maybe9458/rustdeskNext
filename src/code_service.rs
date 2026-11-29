use crate::ui_interface::{get_id, get_option};
use hbb_common::config::Config;
use serde::de::DeserializeOwned;
use serde_derive::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

const CODE_SERVICE_URL_OPTION: &str = "code-service-url";
const CODE_SERVICE_TOKEN_OPTION: &str = "code-service-token";
const CODE_SERVICE_TTL_OPTION: &str = "code-service-ttl";
const DEFAULT_CODE_TTL_SECS: u64 = 300;
const MIN_CODE_TTL_SECS: u64 = 60;
const MAX_CODE_TTL_SECS: u64 = 900;

#[derive(Debug, Clone)]
struct CodeServiceError {
    kind: &'static str,
    message: String,
}

type CodeResult<T> = Result<T, CodeServiceError>;

impl CodeServiceError {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Debug, Serialize)]
struct RegisterRequest<'a> {
    device_id: &'a str,
    public_key: &'a str,
    ttl_secs: u64,
    one_time: bool,
}

#[derive(Debug, Deserialize)]
struct RegisterResponse {
    code: String,
    #[serde(default)]
    expires_at: i64,
}

#[derive(Debug, Deserialize)]
struct ResolveResponse {
    device_id: String,
    #[serde(default)]
    public_key: String,
    #[serde(default)]
    expires_at: i64,
}

#[derive(Debug, Deserialize)]
struct HttpEnvelope {
    status_code: u16,
    body: String,
}

pub(crate) fn get_my_code_json() -> String {
    json_result(get_my_code())
}

pub(crate) fn resolve_code_json(code: &str) -> String {
    json_result(resolve_code(code))
}

pub(crate) fn revoke_code_json(code: &str) -> String {
    json_result(revoke_code(code))
}

fn get_my_code() -> CodeResult<Value> {
    let service_url = service_url()?;
    let device_id = get_id().trim().to_owned();
    if device_id.is_empty() {
        return Err(CodeServiceError::new(
            "invalid_device_id",
            "The local device ID is empty",
        ));
    }
    let public_key = crate::encode64(Config::get_key_pair().1);
    if public_key.is_empty() {
        return Err(CodeServiceError::new(
            "invalid_device_key",
            "The local public key is empty",
        ));
    }
    let body = serde_json::to_string(&RegisterRequest {
        device_id: &device_id,
        public_key: &public_key,
        ttl_secs: code_ttl_secs(),
        one_time: true,
    })
    .map_err(|err| CodeServiceError::new("service_error", err.to_string()))?;
    let (status, response_body) = request("POST", format!("{service_url}/v1/codes"), Some(body))?;
    if status == 404 {
        return Err(CodeServiceError::new(
            "service_error",
            "Code service endpoint not found",
        ));
    }
    check_status(status, &response_body)?;
    let response: RegisterResponse = parse_json(&response_body)?;
    let code = normalize_code(&response.code)?;
    Ok(json!({
        "code": code,
        "expires_at": response.expires_at,
        "device_id": device_id,
    }))
}

fn resolve_code(code: &str) -> CodeResult<Value> {
    let code = normalize_code(code)?;
    let service_url = service_url()?;
    let (status, response_body) =
        request("GET", format!("{service_url}/v1/codes/{code}"), None)?;
    check_status(status, &response_body)?;
    let response: ResolveResponse = parse_json(&response_body)?;
    let device_id = response.device_id.trim().to_owned();
    if device_id.is_empty() {
        return Err(CodeServiceError::new(
            "service_error",
            "Code service returned an empty device ID",
        ));
    }
    Ok(json!({
        "code": code,
        "device_id": device_id,
        "public_key": response.public_key,
        "expires_at": response.expires_at,
    }))
}

fn revoke_code(code: &str) -> CodeResult<Value> {
    let code = normalize_code(code)?;
    let service_url = service_url()?;
    let (status, response_body) =
        request("DELETE", format!("{service_url}/v1/codes/{code}"), None)?;
    if status != 404 {
        check_status(status, &response_body)?;
    }
    Ok(json!({ "code": code }))
}

fn normalize_code(code: &str) -> CodeResult<String> {
    let normalized: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if normalized.len() != 8 || !normalized.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CodeServiceError::new(
            "invalid_code",
            "Code must be exactly 8 digits",
        ));
    }
    Ok(normalized)
}

fn service_url() -> CodeResult<String> {
    let url = get_option(CODE_SERVICE_URL_OPTION);
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        return Err(CodeServiceError::new(
            "not_configured",
            "Code service URL is not configured",
        ));
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(CodeServiceError::new(
            "invalid_config",
            "Code service URL must start with http:// or https://",
        ));
    }
    Ok(url.to_owned())
}

fn code_ttl_secs() -> u64 {
    get_option(CODE_SERVICE_TTL_OPTION)
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|ttl| (MIN_CODE_TTL_SECS..=MAX_CODE_TTL_SECS).contains(ttl))
        .unwrap_or(DEFAULT_CODE_TTL_SECS)
}

fn request_headers() -> String {
    let mut headers = Map::new();
    headers.insert("Content-Type".to_owned(), json!("application/json"));
    headers.insert("Accept".to_owned(), json!("application/json"));
    let token = get_option(CODE_SERVICE_TOKEN_OPTION);
    let token = token.trim();
    if !token.is_empty() {
        headers.insert(
            "Authorization".to_owned(),
            json!(format!("Bearer {token}")),
        );
    }
    Value::Object(headers).to_string()
}

fn request(method: &str, url: String, body: Option<String>) -> CodeResult<(u16, String)> {
    let raw = crate::http_request_sync(url, method.to_owned(), body, request_headers())
        .map_err(|err| {
            CodeServiceError::new(
                "service_unavailable",
                format!("Code service is unreachable: {err}"),
            )
        })?;
    let envelope: HttpEnvelope = parse_json(&raw)?;
    Ok((envelope.status_code, envelope.body))
}

fn parse_json<T: DeserializeOwned>(body: &str) -> CodeResult<T> {
    serde_json::from_str(body).map_err(|err| {
        CodeServiceError::new(
            "service_error",
            format!("Invalid response from code service: {err}"),
        )
    })
}

fn check_status(status: u16, body: &str) -> CodeResult<()> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let kind = match status {
        400 => "invalid_request",
        401 | 403 => "unauthorized",
        404 => "code_not_found",
        409 => "code_conflict",
        410 => "code_expired",
        422 => "invalid_code",
        429 => "rate_limited",
        500..=599 => "service_unavailable",
        _ => "service_error",
    };
    let message = error_message(body)
        .unwrap_or_else(|| format!("Code service returned HTTP {status}"));
    Err(CodeServiceError::new(kind, message))
}

fn error_message(body: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        for key in ["message", "error"] {
            if let Some(message) = value.get(key).and_then(Value::as_str) {
                if !message.trim().is_empty() {
                    return Some(truncate(message));
                }
            }
        }
    }
    let body = body.trim();
    if body.is_empty() {
        None
    } else {
        Some(truncate(body))
    }
}

fn truncate(message: &str) -> String {
    message.chars().take(200).collect()
}

fn json_result(result: CodeResult<Value>) -> String {
    match result {
        Ok(value) => ok_envelope(value),
        Err(err) => error_envelope(&err),
    }
}

fn ok_envelope(value: Value) -> String {
    let mut object = match value {
        Value::Object(object) => object,
        _ => Map::new(),
    };
    object.insert("ok".to_owned(), Value::Bool(true));
    Value::Object(object).to_string()
}

fn error_envelope(err: &CodeServiceError) -> String {
    json!({
        "ok": false,
        "error": err.kind,
        "message": &err.message,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_eight_digit_codes() {
        assert_eq!(
            normalize_code("01234567").ok(),
            Some("01234567".to_owned())
        );
        assert_eq!(
            normalize_code(" 1234 5678 ").ok(),
            Some("12345678".to_owned())
        );
    }

    #[test]
    fn rejects_invalid_codes() {
        for code in ["", "1234567", "123456789", "1234567a", "1234-678"] {
            assert_eq!(
                normalize_code(code).err().map(|err| err.kind),
                Some("invalid_code")
            );
        }
    }

    #[test]
    fn maps_http_status_to_error_kind() {
        for (status, kind) in [
            (400, "invalid_request"),
            (401, "unauthorized"),
            (403, "unauthorized"),
            (404, "code_not_found"),
            (410, "code_expired"),
            (422, "invalid_code"),
            (429, "rate_limited"),
            (503, "service_unavailable"),
        ] {
            assert_eq!(
                check_status(status, "").err().map(|err| err.kind),
                Some(kind)
            );
        }
        assert!(check_status(200, "").is_ok());
        assert!(check_status(204, "").is_ok());
    }

    #[test]
    fn extracts_message_from_error_body() {
        assert_eq!(
            error_message(r#"{"message":"expired"}"#),
            Some("expired".to_owned())
        );
        assert_eq!(
            error_message(r#"{"error":"code_not_found"}"#),
            Some("code_not_found".to_owned())
        );
    }

    #[test]
    fn success_envelope_contains_ok_and_fields() {
        let value: Value =
            serde_json::from_str(&ok_envelope(json!({"code": "12345678"}))).unwrap();
        assert_eq!(value["ok"], Value::Bool(true));
        assert_eq!(
            value["code"],
            Value::String("12345678".to_owned())
        );
    }
}
