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
        net::{TcpListener, TcpStream},
        process::{Child, Command},
        time::{sleep, timeout},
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

const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_RETRY_DELAY: Duration = Duration::from_secs(3);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECT_ATTEMPTS: usize = 2;
const DESKTOP_PORT: u16 = 41238;
const HOST: &str = "www.lyy9458.tech";
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(target_os = "windows")]
const CORE_EXECUTABLE: &str = "easytier-core.exe";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const CORE_EXECUTABLE: &str = "easytier-core";
#[cfg(target_os = "windows")]
const CLI_EXECUTABLE: &str = "easytier-cli.exe";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const CLI_EXECUTABLE: &str = "easytier-cli";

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

#[derive(Debug)]
struct FatalConnectError(String);

impl std::fmt::Display for FatalConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FatalConnectError {}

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

#[derive(Clone)]
struct Coordinator {
    http: reqwest::Client,
    url: reqwest::Url,
    bootstrap: String,
    executable: PathBuf,
}

impl Coordinator {
    fn new() -> ResultType<Self> {
        let executable = std::env::current_exe()?.with_file_name(CORE_EXECUTABLE);
        if !executable.is_file() {
            bail!("EasyTier fallback is unavailable: {CORE_EXECUTABLE} is missing");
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
            return Err(FatalConnectError(
                "EasyTier fallback is unavailable: target has not registered".to_owned(),
            )
            .into());
        }
        Ok(response.error_for_status()?.json().await?)
    }

    fn launch(&self, offer: &Offer, ip: Ipv4Addr, extra_args: &[&str]) -> ResultType<Child> {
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
                "--listeners",
                "udp://0.0.0.0:0",
                "tcp://0.0.0.0:0",
            ])
            .args(extra_args)
            .env("ET_NETWORK_SECRET", &offer.network_secret)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(target_os = "windows")]
        command.creation_flags(CREATE_NO_WINDOW);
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
        bail!("EasyTier stopped before connecting ({status})");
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
        Err(e) => {
            log::warn!("EasyTier P2P connection failed: {e:#}");
            (None, Err(anyhow!("Connection failed")))
        }
    }
}

async fn connect(
    target: Device,
    key: &str,
    signed_peer: &[u8],
) -> ResultType<(Child, Stream, Option<Vec<u8>>)> {
    let coordinator = Coordinator::new()?;
    let cli = coordinator.executable.with_file_name(CLI_EXECUTABLE);
    if !cli.is_file() {
        bail!("EasyTier fallback is unavailable: {CLI_EXECUTABLE} is missing");
    }
    for attempt in 1..=MAX_CONNECT_ATTEMPTS {
        match connect_once(&coordinator, &cli, &target, key, signed_peer).await {
            Ok(conn) => return Ok(conn),
            Err(err) if !err.is::<FatalConnectError>() && attempt < MAX_CONNECT_ATTEMPTS => {
                log::warn!(
                    "EasyTier P2P connection attempt {attempt}/{MAX_CONNECT_ATTEMPTS} failed: {err:#}; retrying"
                );
                sleep(CONNECT_RETRY_DELAY).await;
            }
            Err(err) => return Err(err),
        }
    }
    bail!("Connection failed")
}

async fn connect_once(
    coordinator: &Coordinator,
    cli: &std::path::Path,
    target: &Device,
    key: &str,
    signed_peer: &[u8],
) -> ResultType<(Child, Stream, Option<Vec<u8>>)> {
    let offer: Offer = coordinator
        .request("connect", serde_json::json!({"target": target}))
        .await?;
    if offer.target != *target
        || offer.initiator.id != Config::get_id()
        || offer.initiator.key != encode64(Config::get_key_pair().1)
    {
        return Err(FatalConnectError("EasyTier session identity mismatch".to_owned()).into());
    }
    let (process, transport) = connect_transport(coordinator, cli, &offer).await?;
    transport.set_nodelay(true)?;
    let addr = transport.local_addr()?;
    let mut stream = Stream::from(transport, addr);
    let pk = Client::secure_connection(&target.id, signed_peer.to_vec(), key, &mut stream).await?;
    if !stream.is_secured() || pk.is_none() {
        return Err(FatalConnectError("EasyTier peer authentication failed".to_owned()).into());
    }
    Ok((process, stream, pk))
}

async fn connect_transport(
    coordinator: &Coordinator,
    cli: &std::path::Path,
    offer: &Offer,
) -> ResultType<(Child, TcpStream)> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let rpc_listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let local = listener.local_addr()?;
    let rpc_addr = rpc_listener.local_addr()?.to_string();
    let forward = format!("tcp://{local}/{}:{DESKTOP_PORT}", offer.target_ip);
    drop((listener, rpc_listener));
    let mut process = coordinator.launch(
        offer,
        offer.initiator_ip,
        &[
            "--no-tun",
            "--port-forward",
            &forward,
            "--rpc-portal",
            &rpc_addr,
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            "--tcp-whitelist",
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            "0",
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            "--udp-whitelist",
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            "0",
        ],
    )?;
    let transport = timeout(JOIN_TIMEOUT, async {
        let peer_ip = offer.target_ip.to_string();
        loop {
            check_process(&mut process)?;
            if matches!(
                timeout(
                    Duration::from_secs(1),
                    has_direct_route(cli, &rpc_addr, &peer_ip)
                )
                .await,
                Ok(true)
            ) {
                match timeout(HANDSHAKE_TIMEOUT, wait_for_forwarded_handshake(local)).await {
                    Ok(Ok(stream)) => return Ok::<_, hbb_common::anyhow::Error>(stream),
                    Ok(Err(err)) => {
                        log::trace!("EasyTier forwarded handshake not ready yet: {err:#}");
                    }
                    Err(_) => {
                        log::trace!("EasyTier forwarded handshake timed out; retrying");
                    }
                }
            }
            sleep(Duration::from_millis(400)).await;
        }
    })
    .await
    .context("EasyTier did not establish a direct route in time")??;
    Ok((process, transport))
}

async fn has_direct_route(cli: &std::path::Path, rpc_addr: &str, peer_ip: &str) -> bool {
    #[derive(Deserialize)]
    struct Route {
        ipv4: String,
        path_len: i32,
    }

    // Avoid opening a forwarded stream while only the bootstrap peer is connected.
    let mut command = Command::new(cli);
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);
    let Ok(output) = command
        .args(["-p", rpc_addr, "--output", "json", "route"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
    else {
        return false;
    };
    output.status.success()
        && serde_json::from_slice::<Vec<Route>>(&output.stdout).is_ok_and(|routes| {
            routes
                .iter()
                .any(|route| route.path_len == 1 && route.ipv4.split('/').next() == Some(peer_ip))
        })
}

async fn wait_for_forwarded_handshake(local: SocketAddr) -> ResultType<TcpStream> {
    let stream = TcpStream::connect(local).await?;
    // The local listener accepts before the remote TCP connection is ready.
    // Wait for the beginning of the host's handshake without consuming it.
    if stream.peek(&mut [0u8; 1]).await? == 0 {
        bail!("EasyTier closed the connection before the peer responded");
    }
    Ok(stream)
}

pub(crate) async fn receive_invites(server: ServerPtr) {
    use hbb_common::tokio::time::Instant;

    let Ok(coordinator) = Coordinator::new() else {
        return;
    };
    let mut seen = HashMap::new();
    loop {
        sleep(Duration::from_secs(3)).await;
        if !accepts_incoming() {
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
            let coordinator = coordinator.clone();
            let server = server.clone();
            tokio::spawn(async move {
                if let Err(err) = receive_offer(&coordinator, &offer, server).await {
                    log::trace!("EasyTier incoming connection ended: {err:#}");
                }
            });
        }
    }
}

fn accepts_incoming() -> bool {
    // The overlay peer address cannot be used to evaluate a real-address ACL.
    !config::is_outgoing_only()
        && !Config::is_proxy()
        && Config::get_option("whitelist").trim().is_empty()
        && !config::option2bool("stop-service", &Config::get_option("stop-service"))
}

#[cfg(target_os = "macos")]
fn incoming_listener_lock() -> &'static hbb_common::tokio::sync::Mutex<()> {
    use hbb_common::tokio::sync::Mutex;
    use std::sync::OnceLock;

    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

async fn receive_offer(
    coordinator: &Coordinator,
    offer: &Offer,
    server: ServerPtr,
) -> ResultType<()> {
    #[cfg(target_os = "macos")]
    let (_transport, stream, remote) = timeout(JOIN_TIMEOUT, async {
        // macOS lo0 only configures 127.0.0.1 by default; serialize handshakes on
        // 127.0.0.1:DESKTOP_PORT and release the listener as soon as accepted.
        let _listener_guard = incoming_listener_lock().lock().await;
        let mut incoming = IncomingTransport::start(coordinator, offer)
            .await
            .map_err(|err| {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    warn,
                    "EasyTier could not start for an incoming session: {err}"
                );
                err
            })?;
        let (stream, remote) = incoming.accept(offer).await?;
        let IncomingTransport { process, listener } = incoming;
        drop(listener);
        drop(_listener_guard);
        Ok::<_, hbb_common::anyhow::Error>((process, stream, remote))
    })
    .await
    .context("EasyTier incoming connection timed out")??;
    #[cfg(not(target_os = "macos"))]
    let (_transport, stream, remote) = timeout(JOIN_TIMEOUT, async {
        let mut incoming = IncomingTransport::start(coordinator, offer)
            .await
            .map_err(|err| {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    warn,
                    "EasyTier could not start for an incoming session: {err}"
                );
                err
            })?;
        let (stream, remote) = incoming.accept(offer).await?;
        Ok::<_, hbb_common::anyhow::Error>((incoming, stream, remote))
    })
    .await
    .context("EasyTier incoming connection timed out")??;
    if !accepts_incoming() {
        bail!("EasyTier incoming connection is disabled");
    }
    stream.set_nodelay(true)?;
    server::create_tcp_connection(
        server,
        Stream::from(stream, SocketAddr::from((offer.target_ip, DESKTOP_PORT))),
        remote,
        true,
        Default::default(),
    )
    .await
}

struct IncomingTransport {
    // Stop forwarding before releasing the listener's address.
    process: Child,
    listener: TcpListener,
}

impl IncomingTransport {
    async fn start(coordinator: &Coordinator, offer: &Offer) -> ResultType<Self> {
        #[cfg(target_os = "macos")]
        let local_ip = Ipv4Addr::LOCALHOST;
        #[cfg(not(target_os = "macos"))]
        let local_ip = {
            let [_, _, subnet, host] = offer.target_ip.octets();
            // A distinct loopback address lets each offer keep the same overlay TCP port.
            Ipv4Addr::new(127, 231, subnet, host)
        };
        let listener = TcpListener::bind((local_ip, DESKTOP_PORT)).await?;
        let route = format!("{local_ip}/32->{}/32", offer.target_ip);
        let process = coordinator.launch(
            offer,
            offer.target_ip,
            &[
                "--no-tun",
                "--proxy-networks",
                &route,
                "--tcp-whitelist",
                &DESKTOP_PORT.to_string(),
                "--udp-whitelist",
                "0",
                "--rpc-portal",
                "127.0.0.1:0",
            ],
        )?;
        Ok(Self { process, listener })
    }

    async fn accept(&mut self, offer: &Offer) -> ResultType<(TcpStream, SocketAddr)> {
        loop {
            let (stream, remote) = tokio::select! {
                accepted = self.listener.accept() => accepted?,
                status = self.process.wait() => {
                    bail!("EasyTier stopped before connecting ({})", status?);
                }
            };
            if remote.ip().is_loopback() {
                // EasyTier terminates the local TCP leg. Admission uses the peer in the
                // authenticated offer and RustDesk still authenticates the desktop session.
                return Ok((
                    stream,
                    SocketAddr::from((offer.initiator_ip, remote.port())),
                ));
            }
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
                #[cfg(target_os = "windows")]
                use std::os::windows::process::CommandExt as _;
                let cli_probe = || {
                    std::env::current_exe()
                        .ok()
                        .and_then(|path| {
                            let mut command =
                                std::process::Command::new(path.with_file_name(CLI_EXECUTABLE));
                            #[cfg(target_os = "windows")]
                            command.creation_flags(CREATE_NO_WINDOW);
                            command
                                .args(["--output", "json", "stun"])
                                .stdin(Stdio::null())
                                .stderr(Stdio::null())
                                .output()
                                .ok()
                        })
                        .filter(|output| output.status.success())
                        .and_then(|output| udp_nat_from_stun(&output.stdout))
                };
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                let nat = probe_symmetric_udp().or_else(cli_probe);
                #[cfg(target_os = "windows")]
                let nat = cli_probe();
                UDP_NAT.store(nat.unwrap_or(0), Ordering::Relaxed);
            });
        if thread.is_err() {
            UDP_NAT.store(0, Ordering::Relaxed);
        }
    });
    nat_label(UDP_NAT.load(Ordering::Relaxed))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn probe_symmetric_udp() -> Option<i32> {
    use std::net::{ToSocketAddrs, UdpSocket};
    use stunclient::StunClient;

    // EasyTier's standalone command waits for both TCP and UDP. Reuse a
    // single socket to check for destination-dependent UDP port mapping first.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    let servers = [
        "stun.miwifi.com:3478",
        "stun.chat.bilibili.com:3478",
        "stun.hitv.com:3478",
    ];
    let mut reference: Option<(SocketAddr, StunClient, SocketAddr)> = None;
    for server in servers {
        let Some(addr) = server
            .to_socket_addrs()
            .ok()
            .and_then(|mut addrs| addrs.find(SocketAddr::is_ipv4))
        else {
            continue;
        };
        let mut client = StunClient::new(addr);
        client.set_timeout(Duration::from_secs(2));
        let Ok(mapped) = client.query_external_address(&socket) else {
            continue;
        };
        let Some((reference_addr, reference_client, reference_mapping)) = &reference else {
            reference = Some((addr, client, mapped));
            continue;
        };
        if addr.ip() != reference_addr.ip()
            && mapped.ip() == reference_mapping.ip()
            && mapped.port() != reference_mapping.port()
            && reference_client.query_external_address(&socket).ok() == Some(*reference_mapping)
            && client.query_external_address(&socket).ok() == Some(mapped)
        {
            return Some(6); // EasyTier's Symmetric classification.
        }
    }
    None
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

    #[hbb_common::tokio::test]
    async fn waits_for_the_forwarded_handshake() {
        use hbb_common::tokio::{
            self,
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap();
        let connection = tokio::spawn(super::wait_for_forwarded_handshake(local));
        let (forwarded, _) = listener.accept().await.unwrap();
        drop(forwarded);
        assert!(connection.await.unwrap().is_err());

        let connection = tokio::spawn(super::wait_for_forwarded_handshake(local));
        let (mut forwarded, _) = listener.accept().await.unwrap();
        forwarded.write_all(b"peer").await.unwrap();
        let mut stream = connection.await.unwrap().unwrap();
        let mut handshake = [0; 4];
        stream.read_exact(&mut handshake).await.unwrap();
        assert_eq!(&handshake, b"peer");
    }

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
