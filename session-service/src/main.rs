use base64::{engine::general_purpose::STANDARD, Engine};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{UnparsedPublicKey, ED25519},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::Ipv4Addr,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const ONLINE: Duration = Duration::from_secs(12);
const OFFER_TTL: Duration = Duration::from_secs(40);
const REPLAY_WINDOW: Duration = Duration::from_secs(60);
const MAX_DEVICES: usize = 2048;
const MAX_OFFERS: usize = 256;
const FIRST_SUBNET: u32 = u32::from_be_bytes([10, 231, 0, 0]);

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
struct Device {
    id: String,
    key: String,
}

#[derive(Deserialize)]
struct Signed {
    payload: String,
    signature: String,
}

#[derive(Deserialize)]
struct Envelope {
    device: Device,
    nonce: String,
    timestamp: u64,
    #[serde(flatten)]
    action: Action,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Poll,
    Connect { target: Device },
}

#[derive(Clone, Serialize)]
struct Offer {
    offer_id: String,
    network_secret: String,
    initiator: Device,
    target: Device,
    initiator_ip: Ipv4Addr,
    target_ip: Ipv4Addr,
}

struct Pending {
    created: Instant,
    offer: Offer,
}

#[derive(Default)]
struct Registry {
    devices: HashMap<Device, Instant>,
    replay: HashMap<(Device, String), Instant>,
    pending: HashMap<String, Pending>,
    next_subnet: u16,
}

type Reply = Result<serde_json::Value, (u16, &'static str)>;

impl Registry {
    fn handle(&mut self, signed: Signed, now: Instant, unix_time: u64) -> Reply {
        let message: Envelope =
            serde_json::from_str(&signed.payload).map_err(|_| (400, "invalid_payload"))?;
        let device = message.device;
        let pk = decode_device(&device).ok_or((400, "invalid_device"))?;
        if !valid_nonce(&message.nonce) || message.timestamp.abs_diff(unix_time) > 25 {
            return Err((401, "expired_request"));
        }
        let signature = STANDARD
            .decode(signed.signature)
            .map_err(|_| (401, "invalid_signature"))?;
        UnparsedPublicKey::new(&ED25519, pk)
            .verify(signed.payload.as_bytes(), &signature)
            .map_err(|_| (401, "invalid_signature"))?;

        self.replay
            .retain(|_, when| now.duration_since(*when) < REPLAY_WINDOW);
        self.devices
            .retain(|_, when| now.duration_since(*when) < ONLINE);
        self.pending
            .retain(|_, entry| now.duration_since(entry.created) < OFFER_TTL);
        let replay_key = (device.clone(), message.nonce);
        if self.replay.contains_key(&replay_key) {
            return Err((409, "duplicate_request"));
        }
        if self.replay.len() >= 65_536 {
            return Err((503, "server_busy"));
        }
        self.replay.insert(replay_key, now);
        match message.action {
            Action::Poll => {
                if self.devices.len() >= MAX_DEVICES && !self.devices.contains_key(&device) {
                    return Err((503, "server_busy"));
                }
                self.devices.insert(device.clone(), now);
                let offers: Vec<_> = self
                    .pending
                    .values()
                    .filter_map(|pending| {
                        (pending.offer.target == device).then_some(&pending.offer)
                    })
                    .collect();
                Ok(serde_json::json!({ "offers": offers }))
            }
            Action::Connect { target } => {
                if target.id == device.id || decode_device(&target).is_none() {
                    return Err((400, "invalid_target"));
                }
                if !self.devices.contains_key(&target) {
                    return Err((404, "target_not_available"));
                }
                if self.pending.len() >= MAX_OFFERS
                    || self
                        .pending
                        .values()
                        .filter(|p| p.offer.initiator == device)
                        .count()
                        >= 2
                    || self
                        .pending
                        .values()
                        .filter(|p| p.offer.target == target)
                        .count()
                        >= 4
                {
                    return Err((429, "too_many_pending_sessions"));
                }
                let subnet = FIRST_SUBNET + u32::from(self.next_subnet) * 4;
                self.next_subnet = (self.next_subnet + 1) % 16_384;
                let offer = Offer {
                    offer_id: random_value::<16>()?,
                    network_secret: random_value::<32>()?,
                    initiator: device,
                    target,
                    initiator_ip: Ipv4Addr::from(subnet + 1),
                    target_ip: Ipv4Addr::from(subnet + 2),
                };
                self.pending.insert(
                    offer.offer_id.clone(),
                    Pending {
                        created: now,
                        offer: offer.clone(),
                    },
                );
                Ok(serde_json::json!(offer))
            }
        }
    }
}

fn decode_device(device: &Device) -> Option<[u8; 32]> {
    if device.id.is_empty()
        || device.id.len() > 64
        || !device
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let key: [u8; 32] = STANDARD.decode(&device.key).ok()?.try_into().ok()?;
    (STANDARD.encode(key) == device.key).then_some(key)
}

fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit())
}

fn random_value<const N: usize>() -> Result<String, (u16, &'static str)> {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| (500, "entropy_unavailable"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn handle(registry: &mut Registry, request: &mut Request) -> Reply {
    if request.url() == "/healthz" && request.method() == &Method::Get {
        return Ok(serde_json::json!({"status":"ok"}));
    }
    if request.url() != "/v1/easytier" {
        return Err((404, "not_found"));
    }
    if request.method() != &Method::Post {
        return Err((405, "method_not_allowed"));
    }
    let size = request
        .body_length()
        .filter(|n| *n <= 4096)
        .ok_or((413, "invalid_body_size"))?;
    let mut body = vec![0u8; size];
    request
        .as_reader()
        .read_exact(&mut body)
        .map_err(|_| (400, "invalid_body"))?;
    let signed = serde_json::from_slice(&body).map_err(|_| (400, "invalid_body"))?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| (500, "clock_error"))?
        .as_secs();
    registry.handle(signed, Instant::now(), timestamp)
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let bind = std::env::var("SESSION_SERVICE_BIND").unwrap_or_else(|_| "127.0.0.1:8081".into());
    let server = Server::http(&bind)?;
    let mut registry = Registry::default();
    for mut request in server.incoming_requests() {
        let (status, body) = match handle(&mut registry, &mut request) {
            Ok(body) => (200, body),
            Err((status, error)) => (status, serde_json::json!({ "error": error })),
        };
        let mut response =
            Response::from_string(body.to_string()).with_status_code(StatusCode(status));
        if let Ok(header) = Header::from_bytes("Content-Type", "application/json") {
            response.add_header(header);
        }
        if let Ok(header) = Header::from_bytes("Cache-Control", "no-store") {
            response.add_header(header);
        }
        if let Err(err) = request.respond(response) {
            eprintln!("session response failed: {err}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn device(id: &str) -> (Device, Ed25519KeyPair) {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        (
            Device {
                id: id.into(),
                key: STANDARD.encode(pair.public_key().as_ref()),
            },
            pair,
        )
    }

    fn request(
        device: &Device,
        pair: &Ed25519KeyPair,
        n: u32,
        action: &str,
        field: serde_json::Value,
    ) -> Signed {
        let mut message = serde_json::json!({
            "device": device,
            "nonce": format!("{n:032x}"),
            "timestamp": 1000,
            "action": action,
        });
        if !field.is_null() {
            message["target"] = field;
        }
        let payload = message.to_string();
        Signed {
            signature: STANDARD.encode(pair.sign(payload.as_bytes()).as_ref()),
            payload,
        }
    }

    #[test]
    fn only_the_intended_device_receives_each_offer() {
        let mut registry = Registry::default();
        let now = Instant::now();
        let (a, a_key) = device("1001");
        let (b, b_key) = device("1002");
        let (impostor, impostor_key) = device("1002");
        let target = serde_json::json!(b);
        for (device, key) in [(&b, &b_key), (&impostor, &impostor_key)] {
            registry
                .handle(
                    request(device, key, 1, "poll", serde_json::Value::Null),
                    now,
                    1000,
                )
                .unwrap();
        }
        let offer = registry
            .handle(request(&a, &a_key, 1, "connect", target.clone()), now, 1000)
            .unwrap();
        let retry = registry
            .handle(request(&a, &a_key, 2, "connect", target), now, 1000)
            .unwrap();
        assert_ne!(retry["offer_id"], offer["offer_id"]);
        assert_ne!(retry["target_ip"], offer["target_ip"]);
        let inbox = registry
            .handle(
                request(&b, &b_key, 2, "poll", serde_json::Value::Null),
                now,
                1000,
            )
            .unwrap();
        let offers = inbox["offers"].as_array().unwrap();
        assert_eq!(offers.len(), 2);
        assert!(offers.contains(&offer));
        assert!(offers.contains(&retry));
        let wrong_inbox = registry
            .handle(
                request(&impostor, &impostor_key, 2, "poll", serde_json::Value::Null),
                now,
                1000,
            )
            .unwrap();
        assert_eq!(wrong_inbox["offers"], serde_json::json!([]));
        let expired = registry
            .handle(
                request(&b, &b_key, 3, "poll", serde_json::Value::Null),
                now + OFFER_TTL,
                1000,
            )
            .unwrap();
        assert_eq!(expired["offers"], serde_json::json!([]));
    }

    #[test]
    fn rejects_a_replayed_or_forged_registration() {
        let mut registry = Registry::default();
        let now = Instant::now();
        let (a, a_key) = device("1001");
        let (_, wrong_key) = device("1002");
        let request_a = || request(&a, &a_key, 1, "poll", serde_json::Value::Null);
        assert!(registry.handle(request_a(), now, 1000).is_ok());
        assert_eq!(
            registry.handle(request_a(), now, 1000),
            Err((409, "duplicate_request"))
        );
        assert_eq!(
            registry.handle(
                request(&a, &wrong_key, 2, "poll", serde_json::Value::Null),
                now,
                1000
            ),
            Err((401, "invalid_signature"))
        );
    }
}
