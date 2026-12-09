use crate::{
    client::Client,
    decode_id_pk, encode64, get_rs_pk,
    kcp_stream::KcpStream,
    server::{self, ServerPtr},
};
use hbb_common::{
    anyhow::{anyhow, Context},
    bail,
    config::{self, Config},
    log,
    sodiumoxide::crypto::sign,
    tokio::{
        self,
        net::{TcpListener, TcpSocket, TcpStream},
        process::{Child, Command},
        time::{sleep, timeout, Instant},
    },
    ResultType, Stream,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const JOIN_TIMEOUT: Duration = Duration::from_secs(28);
const DESKTOP_PORT: u16 = 41238;
const HOST: &str = "www.lyy9458.tech";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

type ConnectionResult = ResultType<(
    (
        Stream,
        bool,
        Option<Vec<u8>>,
        Option<KcpStream>,
        &'static str,
    ),
    (i32, String),
)>;

#[derive(Debug)]
pub(crate) struct NativeDirectUnavailable {
    pub(crate) signed_peer: Vec<u8>,
    pub(crate) rendezvous_server: String,
}

impl std::fmt::Display for NativeDirectUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Failed to make direct connection to remote desktop (relay disabled): Please try later",
        )
    }
}

impl std::error::Error for NativeDirectUnavailable {}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
struct Device {
    id: String,
    key: String,
}

#[derive(Deserialize)]
struct Offer {
    offer_id: String,
    network_secret: String,
    initiator: Device,
    target: Device,
    initiator_ip: Ipv4Addr,
    target_ip: Ipv4Addr,
}

#[derive(Deserialize)]
struct Inbox {
    offers: Vec<Offer>,
}

struct Coordinator {
    http: reqwest::Client,
    url: reqwest::Url,
    bootstrap: String,
    executable: PathBuf,
}

impl Coordinator {
    fn new() -> ResultType<Self> {
        let executable = std::env::current_exe()?.with_file_name("easytier-core.exe");
        if !executable.is_file() {
            bail!("EasyTier fallback is unavailable: easytier-core.exe is missing");
        }
        let configured = Config::get_option("easytier-session-url");
        let url = if configured.is_empty() {
            reqwest::Url::parse("https://www.lyy9458.tech/v1/easytier")?
        } else {
            reqwest::Url::parse(&configured)?
        };
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            bail!("EasyTier session URL must use HTTPS");
        }
        let configured = Config::get_option("easytier-bootstrap");
        let bootstrap = if configured.is_empty() {
            "tcp://www.lyy9458.tech:11010".to_owned()
        } else {
            configured
        };
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(4))
            .build()?;
        Ok(Self {
            http,
            url,
            bootstrap,
            executable,
        })
    }

    async fn request<T: serde::de::DeserializeOwned>(
        &self,
        action: &str,
        fields: serde_json::Value,
    ) -> ResultType<T> {
        let (secret, public) = Config::get_key_pair();
        let secret = sign::SecretKey::from_slice(&secret)
            .ok_or_else(|| anyhow!("EasyTier device signing key is unavailable"))?;
        let device = Device {
            id: Config::get_id(),
            key: encode64(public),
        };
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let mut request = serde_json::json!({
            "device": device,
            "timestamp": timestamp,
            "nonce": Uuid::new_v4().simple().to_string(),
            "action": action,
        });
        if let (Some(request), Some(fields)) = (request.as_object_mut(), fields.as_object()) {
            request.extend(fields.clone());
        }
        let payload = serde_json::to_string(&request)?;
        let signed = serde_json::json!({
            "signature": encode64(sign::sign_detached(payload.as_bytes(), &secret).to_bytes()),
            "payload": payload,
        });
        let response = self
            .http
            .post(self.url.clone())
            .json(&signed)
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND && action == "connect" {
            bail!("EasyTier fallback is unavailable: target has not registered");
        }
        Ok(response.error_for_status()?.json().await?)
    }

    fn launch(&self, offer: &Offer, ip: Ipv4Addr) -> ResultType<Child> {
        let (a, b) = (u32::from(offer.initiator_ip), u32::from(offer.target_ip));
        if a & 3 != 1
            || a.checked_add(1) != Some(b)
            || offer.initiator_ip.octets()[..2] != [10, 231]
            || !is_hex(&offer.offer_id, 32)
            || !is_hex(&offer.network_secret, 64)
        {
            bail!("Invalid EasyTier session configuration");
        }
        let name = format!("rustdesknext-{}", offer.offer_id);
        let mut command = Command::new(&self.executable);
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("ET_")
            {
                command.env_remove(key);
            }
        }
        command
            .args([
                "--instance-name",
                &name,
                "--network-name",
                &name,
                "--ipv4",
                &format!("{ip}/30"),
                "--peers",
                &self.bootstrap,
                "--p2p-only",
                "--disable-relay-data",
                "--rpc-portal",
                "127.0.0.1:0",
                "--listeners",
                "udp://0.0.0.0:0",
                "tcp://0.0.0.0:0",
            ])
            .env("ET_NETWORK_SECRET", &offer.network_secret)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .kill_on_drop(true);
        command
            .spawn()
            .context("Could not start EasyTier")
            .map_err(Into::into)
    }
}

fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn check_process(child: &mut Child) -> ResultType<()> {
    if let Some(status) = child.try_wait()? {
        bail!("EasyTier stopped before connecting ({status}); check the virtual network adapter");
    }
    Ok(())
}

pub(crate) async fn after_native_attempt(
    peer: &str,
    key: &str,
    result: ConnectionResult,
) -> (Option<Child>, ConnectionResult) {
    let Err(error) = &result else {
        return (None, result);
    };
    let Some(native) = error.downcast_ref::<NativeDirectUnavailable>() else {
        return (None, result);
    };
    let effective_key = if key.is_empty() {
        config::RS_PUB_KEY
    } else {
        key
    };
    let Some(server_key) = get_rs_pk(effective_key) else {
        return (None, result);
    };
    let Ok((id, public)) = decode_id_pk(&native.signed_peer, &server_key) else {
        return (None, result);
    };
    if id != peer
        || Config::is_proxy()
        || (Config::get_option("easytier-session-url").is_empty()
            && native.rendezvous_server != HOST
            && native.rendezvous_server != format!("{HOST}:21116"))
    {
        return (None, result);
    }
    let target = Device {
        id,
        key: encode64(public),
    };
    match connect(target, effective_key, &native.signed_peer).await {
        Ok((process, stream, pk)) => (
            Some(process),
            Ok((
                (stream, true, pk, None, "EasyTier"),
                (0, native.rendezvous_server.clone()),
            )),
        ),
        Err(e) => (None, Err(e.context("EasyTier P2P connection failed"))),
    }
}

async fn connect(
    target: Device,
    key: &str,
    signed_peer: &[u8],
) -> ResultType<(Child, Stream, Option<Vec<u8>>)> {
    let coordinator = Coordinator::new()?;
    let offer: Offer = coordinator
        .request("connect", serde_json::json!({"target": target}))
        .await?;
    if offer.target != target
        || offer.initiator.id != Config::get_id()
        || offer.initiator.key != encode64(Config::get_key_pair().1)
    {
        bail!("EasyTier session identity mismatch");
    }
    let mut process = coordinator.launch(&offer, offer.initiator_ip)?;
    let peer = SocketAddr::from((offer.target_ip, DESKTOP_PORT));
    let transport = timeout(JOIN_TIMEOUT, async {
        loop {
            check_process(&mut process)?;
            let socket = TcpSocket::new_v4()?;
            if socket
                .bind(SocketAddr::from((offer.initiator_ip, 0)))
                .is_ok()
            {
                if let Ok(Ok(stream)) =
                    timeout(Duration::from_millis(900), socket.connect(peer)).await
                {
                    return Ok::<_, hbb_common::anyhow::Error>(stream);
                }
            }
            sleep(Duration::from_millis(300)).await;
        }
    })
    .await
    .context("EasyTier did not establish a direct route in time")??;
    transport.set_nodelay(true)?;
    let addr = transport.local_addr()?;
    let mut stream = Stream::from(transport, addr);
    let pk = Client::secure_connection(&target.id, signed_peer.to_vec(), key, &mut stream).await?;
    if !stream.is_secured() || pk.is_none() {
        bail!("EasyTier peer authentication failed");
    }
    Ok((process, stream, pk))
}

pub(crate) async fn receive_invites(server: ServerPtr) {
    let Ok(coordinator) = Coordinator::new() else {
        return;
    };
    let mut seen = HashMap::new();
    loop {
        sleep(Duration::from_secs(3)).await;
        // The VPN endpoint cannot be used to evaluate the host's real-address ACL.
        if config::is_outgoing_only()
            || Config::is_proxy()
            || !Config::get_option("whitelist").trim().is_empty()
            || config::option2bool("stop-service", &Config::get_option("stop-service"))
        {
            continue;
        }
        let inbox: Inbox = match coordinator.request("poll", serde_json::Value::Null).await {
            Ok(inbox) => inbox,
            Err(err) => {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    debug,
                    "EasyTier coordinator unavailable: {err}"
                );
                continue;
            }
        };
        seen.retain(|_, when: &mut Instant| when.elapsed() < Duration::from_secs(60));
        for offer in inbox.offers {
            if seen.contains_key(&offer.offer_id)
                || offer.target.id != Config::get_id()
                || offer.target.key != encode64(Config::get_key_pair().1)
            {
                continue;
            }
            seen.insert(offer.offer_id.clone(), Instant::now());
            let mut process = match coordinator.launch(&offer, offer.target_ip) {
                Ok(process) => process,
                Err(err) => {
                    hbb_common::throttled_log!(
                        Duration::from_secs(60),
                        warn,
                        "EasyTier could not start for an incoming session: {err}"
                    );
                    continue;
                }
            };
            let server = server.clone();
            tokio::spawn(async move {
                match timeout(JOIN_TIMEOUT, accept(&offer, &mut process)).await {
                    Ok(Ok((stream, remote))) => {
                        let result = server::create_tcp_connection(
                            server,
                            Stream::from(stream, SocketAddr::from((offer.target_ip, DESKTOP_PORT))),
                            remote,
                            true,
                            Default::default(),
                        )
                        .await;
                        if let Err(err) = result {
                            log::trace!("EasyTier incoming connection ended: {err}");
                        }
                    }
                    Ok(Err(err)) => log::trace!("EasyTier incoming connection failed: {err}"),
                    Err(_) => log::trace!("EasyTier incoming connection timed out"),
                }
            });
        }
    }
}

async fn accept(offer: &Offer, process: &mut Child) -> ResultType<(TcpStream, SocketAddr)> {
    let listener = loop {
        check_process(process)?;
        match TcpListener::bind((offer.target_ip, DESKTOP_PORT)).await {
            Ok(listener) => break listener,
            Err(err) if err.kind() == std::io::ErrorKind::AddrNotAvailable => {
                sleep(Duration::from_millis(300)).await;
            }
            Err(err) => return Err(err.into()),
        }
    };
    loop {
        let (stream, remote) = listener.accept().await?;
        if remote.ip() == std::net::IpAddr::V4(offer.initiator_ip) {
            stream.set_nodelay(true)?;
            return Ok((stream, remote));
        }
    }
}

pub(crate) fn local_nat_type() -> &'static str {
    use std::sync::{
        atomic::{AtomicI32, Ordering},
        Once,
    };

    static PROBE: Once = Once::new();
    static UDP_NAT: AtomicI32 = AtomicI32::new(-1);
    PROBE.call_once(|| {
        let thread = std::thread::Builder::new()
            .name("easytier-stun".to_owned())
            .spawn(|| {
                use std::os::windows::process::CommandExt as _;
                let nat = std::env::current_exe()
                    .ok()
                    .and_then(|path| {
                        std::process::Command::new(path.with_file_name("easytier-cli.exe"))
                            .args(["--output", "json", "stun"])
                            .creation_flags(CREATE_NO_WINDOW)
                            .stdin(Stdio::null())
                            .stderr(Stdio::null())
                            .output()
                            .ok()
                    })
                    .filter(|output| output.status.success())
                    .and_then(|output| udp_nat_from_stun(&output.stdout))
                    .unwrap_or(0);
                UDP_NAT.store(nat, Ordering::Relaxed);
            });
        if thread.is_err() {
            UDP_NAT.store(0, Ordering::Relaxed);
        }
    });
    nat_label(UDP_NAT.load(Ordering::Relaxed))
}

fn udp_nat_from_stun(output: &[u8]) -> Option<i32> {
    let report: serde_json::Value = serde_json::from_slice(output).ok()?;
    let nat = report.get("udp_nat_type")?;
    if let Some(name) = nat.as_str() {
        return match name {
            "Unknown" => Some(0),
            "OpenInternet" => Some(1),
            "NoPAT" => Some(2),
            "FullCone" => Some(3),
            "Restricted" => Some(4),
            "PortRestricted" => Some(5),
            "Symmetric" => Some(6),
            "SymUdpFirewall" => Some(7),
            "SymmetricEasyInc" => Some(8),
            "SymmetricEasyDec" => Some(9),
            _ => None,
        };
    }
    i32::try_from(nat.as_i64()?).ok().filter(|code| *code >= 0)
}

fn nat_label(udp_nat: i32) -> &'static str {
    match udp_nat {
        -1 => "detecting",
        1 => "Open Internet",
        2 => "No PAT",
        3 => "NAT1",
        4 => "NAT2",
        5 => "NAT3",
        6 | 8 | 9 => "NAT4",
        7 => "UDP Firewall",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::{nat_label, udp_nat_from_stun};

    #[test]
    fn displays_udp_nat_from_easytier() {
        let cases: &[(&[u8], &str)] = &[
            (
                br#"{"udp_nat_type":"PortRestricted","tcp_nat_type":"NoPAT"}"#,
                "NAT3",
            ),
            (br#"{"udp_nat_type":"Symmetric"}"#, "NAT4"),
            (br#"{"udp_nat_type":"SymmetricEasyInc"}"#, "NAT4"),
            (br#"{"udp_nat_type":5}"#, "NAT3"),
        ];
        for (report, label) in cases {
            assert_eq!(nat_label(udp_nat_from_stun(report).unwrap_or(0)), *label);
        }
    }

    #[test]
    fn missing_or_unrecognized_udp_nat_is_unknown() {
        assert_eq!(udp_nat_from_stun(br#"{"udp_nat_type":"Unknown"}"#), Some(0));
        assert_eq!(udp_nat_from_stun(br#"{"tcp_nat_type":"NoPAT"}"#), None);
        assert_eq!(udp_nat_from_stun(br#"{"udp_nat_type":"Unexpected"}"#), None);
        assert_eq!(udp_nat_from_stun(br#"{"udp_nat_type":-1}"#), None);
        assert_eq!(udp_nat_from_stun(b"invalid JSON"), None);
        assert_eq!(nat_label(0), "unknown");
    }
}
