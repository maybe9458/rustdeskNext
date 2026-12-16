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
    sysinfo::{Pid, ProcessRefreshKind, System},
    tokio::{
        self,
        net::{TcpListener, TcpStream},
        process::{Child, Command},
        sync::Notify,
        time::{sleep, timeout},
    },
    ResultType, Stream,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicI32, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex as StdMutex, Once, OnceLock,
    },
    time::{Duration, Instant as StdInstant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_RETRY_DELAY: Duration = Duration::from_secs(3);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PROCESS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const STALE_CLEANUP_MIN_INTERVAL: Duration = Duration::from_secs(2);
const MAX_CONNECT_ATTEMPTS: usize = 2;
const DESKTOP_PORT: u16 = 41238;
const HOST: &str = "www.lyy9458.tech";
const INSTANCE_PREFIX: &str = "rustdesknext-";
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

static NETWORK_GEN: AtomicU64 = AtomicU64::new(0);
static NETWORK_NOTIFY: Notify = Notify::const_new();
static ACTIVE_CHILDREN: OnceLock<StdMutex<HashSet<u32>>> = OnceLock::new();
static LAST_STALE_CLEANUP: OnceLock<StdMutex<Option<StdInstant>>> = OnceLock::new();
static PENDING_INCOMING: OnceLock<StdMutex<HashMap<String, (String, Arc<Notify>)>>> =
    OnceLock::new();
static SHUTDOWN_HOOK: Once = Once::new();

fn active_children() -> &'static StdMutex<HashSet<u32>> {
    ACTIVE_CHILDREN.get_or_init(|| StdMutex::new(HashSet::new()))
}

fn pending_incoming() -> &'static StdMutex<HashMap<String, (String, Arc<Notify>)>> {
    PENDING_INCOMING.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn register_shutdown_hook() {
    SHUTDOWN_HOOK.call_once(|| {
        shutdown_hooks::add_shutdown_hook(kill_active_children_on_exit);
    });
}

extern "C" fn kill_active_children_on_exit() {
    let pids: Vec<u32> = active_children().lock().unwrap().iter().copied().collect();
    for pid in pids {
        terminate_pid(pid);
    }
}

pub(crate) fn on_network_changed() {
    NETWORK_GEN.fetch_add(1, Ordering::AcqRel);
    NETWORK_NOTIFY.notify_waiters();
    refresh_local_nat_type();
}

pub(crate) struct EasyTierProcess {
    child: Option<Child>,
    pid: Option<u32>,
    #[cfg(target_os = "windows")]
    instance_name: String,
}

impl EasyTierProcess {
    fn new(child: Child, instance_name: String) -> Self {
        register_shutdown_hook();
        let pid = child.id();
        if let Some(pid) = pid {
            active_children().lock().unwrap().insert(pid);
        }
        #[cfg(target_os = "windows")]
        if let Some(handle) = child.raw_handle() {
            assign_to_kill_on_close_job(handle);
        }
        #[cfg(not(target_os = "windows"))]
        let _ = instance_name;
        Self {
            child: Some(child),
            pid,
            #[cfg(target_os = "windows")]
            instance_name,
        }
    }

    fn try_wait(&mut self) -> ResultType<Option<std::process::ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        Ok(child.try_wait()?)
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self.child.as_mut() {
            Some(child) => child.wait().await,
            None => std::future::pending().await,
        }
    }

    pub(crate) async fn shutdown(mut self) {
        let pid = self.pid.take();
        if let Some(mut child) = self.child.take() {
            let killed = matches!(
                timeout(PROCESS_SHUTDOWN_TIMEOUT, child.kill()).await,
                Ok(Ok(()))
            );
            if !killed {
                if let Some(pid) = pid {
                    terminate_pid(pid);
                }
                let _ = child.try_wait();
            }
        } else if let Some(pid) = pid {
            terminate_pid(pid);
        }
        if let Some(pid) = pid {
            active_children().lock().unwrap().remove(&pid);
        }
        #[cfg(target_os = "windows")]
        {
            let name = self.instance_name.clone();
            let _ = tokio::task::spawn_blocking(move || {
                cleanup_windows_wintun_adapters(&[name], false);
            })
            .await;
        }
    }
}

impl Drop for EasyTierProcess {
    fn drop(&mut self) {
        let pid = self.pid.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            if let Some(pid) = pid {
                terminate_pid(pid);
            }
            let _ = child.try_wait();
        } else if let Some(pid) = pid {
            terminate_pid(pid);
        }
        if let Some(pid) = pid {
            active_children().lock().unwrap().remove(&pid);
        }
    }
}

#[cfg(target_os = "windows")]
fn terminate_pid(pid: u32) {
    use windows::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
            PROCESS_TERMINATE,
        },
    };

    if pid == 0 {
        return;
    }
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) {
            let _ = TerminateProcess(handle, 1);
            let _ = WaitForSingleObject(handle, 500);
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn terminate_pid(pid: u32) {
    if let Ok(pid) = hbb_common::libc::pid_t::try_from(pid) {
        if pid > 1 {
            unsafe {
                hbb_common::libc::kill(pid, hbb_common::libc::SIGKILL);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn assign_to_kill_on_close_job(process_handle: std::os::windows::io::RawHandle) {
    use std::ptr::{null, null_mut};
    use winapi::{
        shared::{
            minwindef::{BOOL, DWORD, FALSE, LPVOID},
            ntdef::LPCWSTR,
        },
        um::winnt::{
            JobObjectExtendedLimitInformation, HANDLE, JOBOBJECTINFOCLASS,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
    };

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(lpJobAttributes: LPVOID, lpName: LPCWSTR) -> HANDLE;
        fn SetInformationJobObject(
            hJob: HANDLE,
            JobObjectInformationClass: JOBOBJECTINFOCLASS,
            lpJobObjectInformation: LPVOID,
            cbJobObjectInformationLength: DWORD,
        ) -> BOOL;
        fn AssignProcessToJobObject(hJob: HANDLE, hProcess: HANDLE) -> BOOL;
    }

    static CHILD_JOB: OnceLock<usize> = OnceLock::new();
    let job = *CHILD_JOB.get_or_init(|| unsafe {
        let handle = CreateJobObjectW(null_mut(), null());
        if handle.is_null() {
            return 0;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            &mut info as *mut _ as LPVOID,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
        ) == FALSE
        {
            return 0;
        }
        handle as usize
    });
    if job == 0 {
        return;
    }
    unsafe {
        if AssignProcessToJobObject(job as HANDLE, process_handle as HANDLE) == FALSE {
            log::debug!(
                "AssignProcessToJobObject failed for EasyTier child: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn spawn_bound_child(mut command: Command) -> std::io::Result<Child> {
    use std::sync::mpsc;

    struct SpawnRequest {
        command: Command,
        handle: tokio::runtime::Handle,
        reply: mpsc::SyncSender<std::io::Result<Child>>,
    }

    // PR_SET_PDEATHSIG binds to the spawning OS thread, not the process.
    // Spawn from a single persistent thread so Tokio worker/blocking thread
    // exits never kill a live EasyTier child while parent process death always does.
    static SPAWNER: OnceLock<Option<mpsc::Sender<SpawnRequest>>> = OnceLock::new();
    let tx = SPAWNER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<SpawnRequest>();
        let started = std::thread::Builder::new()
            .name("easytier-spawner".to_owned())
            .spawn(move || {
                let parent_pid = unsafe { hbb_common::libc::getpid() };
                while let Ok(mut req) = rx.recv() {
                    unsafe {
                        req.command.pre_exec(move || {
                            if hbb_common::libc::prctl(
                                hbb_common::libc::PR_SET_PDEATHSIG,
                                hbb_common::libc::SIGKILL,
                            ) != 0
                            {
                                return Err(std::io::Error::last_os_error());
                            }
                            if hbb_common::libc::getppid() != parent_pid {
                                hbb_common::libc::_exit(1);
                            }
                            Ok(())
                        });
                    }
                    let _guard = req.handle.enter();
                    let _ = req.reply.send(req.command.spawn());
                }
            });
        started.ok().map(|_| tx)
    });
    if let Some(tx) = tx {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(SpawnRequest {
                command,
                handle: tokio::runtime::Handle::current(),
                reply: reply_tx,
            })
            .is_ok()
        {
            if let Ok(res) = reply_rx.recv() {
                return res;
            }
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "EasyTier spawner channel closed",
        ));
    }
    command.spawn()
}

#[cfg(not(target_os = "linux"))]
fn spawn_bound_child(mut command: Command) -> std::io::Result<Child> {
    command.spawn()
}

#[derive(Clone, Debug)]
struct ProcessSnapshot {
    pid: u32,
    parent_pid: Option<u32>,
    name: String,
    cmd: Vec<String>,
    start_time: u64,
}

fn is_rustdesk_easytier_process(name: &str, cmd: &[String]) -> bool {
    let lower_name = name.to_ascii_lowercase();
    if lower_name != "easytier-core" && lower_name != "easytier-core.exe" {
        return false;
    }
    cmd.iter().any(|arg| arg.starts_with(INSTANCE_PREFIX))
}

fn is_rustdesk_parent_name(parent_name: &str, current_exe_name: &str) -> bool {
    let parent = parent_name.to_ascii_lowercase();
    let current = current_exe_name.to_ascii_lowercase();
    (!current.is_empty() && parent == current) || parent.contains("rustdesk")
}

fn find_stale_easytier_pids(
    processes: &[ProcessSnapshot],
    active_pids: &HashSet<u32>,
    current_pid: u32,
    current_exe_name: &str,
    is_unix: bool,
) -> Vec<u32> {
    let by_pid: HashMap<u32, &ProcessSnapshot> =
        processes.iter().map(|proc| (proc.pid, proc)).collect();
    let mut stale = Vec::new();
    for proc in processes {
        if !is_rustdesk_easytier_process(&proc.name, &proc.cmd) || active_pids.contains(&proc.pid) {
            continue;
        }
        let is_orphan = match proc.parent_pid {
            None => true,
            Some(ppid) if ppid == current_pid => true,
            Some(1) if is_unix => true,
            Some(ppid) => match by_pid.get(&ppid) {
                None => true,
                Some(parent) => {
                    (parent.start_time > 0 && proc.start_time > 0 && parent.start_time > proc.start_time)
                        || !is_rustdesk_parent_name(&parent.name, current_exe_name)
                }
            },
        };
        if is_orphan {
            stale.push(proc.pid);
        }
    }
    stale
}

#[cfg(any(target_os = "windows", test))]
fn is_stale_rustdesk_wintun_adapter(
    hardware_id: &str,
    device_desc: &str,
    friendly_name: &str,
    stale_overlay_names: &HashSet<String>,
) -> bool {
    let is_wintun = hardware_id.to_ascii_lowercase().contains("wintun")
        || device_desc.to_ascii_lowercase().contains("wintun");
    if !is_wintun {
        return false;
    }
    let lower_friendly = friendly_name.trim().to_ascii_lowercase();
    lower_friendly.starts_with(INSTANCE_PREFIX)
        || (!lower_friendly.is_empty() && stale_overlay_names.contains(&lower_friendly))
}

#[cfg(target_os = "windows")]
fn cleanup_windows_wintun_adapters(explicit_names: &[String], sweep_overlay_subnet: bool) {
    use std::ptr::null_mut;
    use winapi::{
        shared::{
            devguid::GUID_DEVCLASS_NET,
            guiddef::GUID,
            minwindef::{DWORD, FALSE},
            winerror::ERROR_NO_MORE_ITEMS,
        },
        um::{
            handleapi::INVALID_HANDLE_VALUE,
            setupapi::{
                SetupDiCallClassInstaller, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
                SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW,
                SetupDiSetClassInstallParamsW, DIF_REMOVE, DIGCF_PRESENT, DI_REMOVEDEVICE_GLOBAL,
                SPDRP_DEVICEDESC, SPDRP_FRIENDLYNAME, SPDRP_HARDWAREID, SP_CLASSINSTALL_HEADER,
                SP_DEVINFO_DATA, SP_REMOVEDEVICE_PARAMS,
            },
        },
    };

    unsafe fn read_dev_reg_prop(
        dev_info: winapi::um::setupapi::HDEVINFO,
        dev_data: &mut SP_DEVINFO_DATA,
        prop: DWORD,
    ) -> String {
        let mut required: DWORD = 0;
        SetupDiGetDeviceRegistryPropertyW(
            dev_info,
            dev_data,
            prop,
            null_mut(),
            null_mut(),
            0,
            &mut required,
        );
        if required == 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (required as usize + 1) / 2];
        if SetupDiGetDeviceRegistryPropertyW(
            dev_info,
            dev_data,
            prop,
            null_mut(),
            buf.as_mut_ptr() as *mut u8,
            required,
            null_mut(),
        ) == FALSE
        {
            return String::new();
        }
        String::from_utf16_lossy(&buf)
            .replace('\0', " ")
            .trim()
            .to_owned()
    }

    let mut stale_overlay_names: HashSet<String> = explicit_names
        .iter()
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .collect();
    if sweep_overlay_subnet {
        for iface in default_net::get_interfaces() {
            let desc = iface.description.as_deref().unwrap_or("");
            let has_overlay_ip = iface
                .ipv4
                .iter()
                .any(|net| net.addr.octets()[..2] == [10, 231]);
            if has_overlay_ip && desc.to_ascii_lowercase().contains("wintun") {
                if let Some(friendly) = iface.friendly_name {
                    let lower = friendly.trim().to_ascii_lowercase();
                    if !lower.is_empty() {
                        stale_overlay_names.insert(lower);
                    }
                }
                let lower = iface.name.trim().to_ascii_lowercase();
                if !lower.is_empty() {
                    stale_overlay_names.insert(lower);
                }
            }
        }
    }

    unsafe {
        let dev_info = SetupDiGetClassDevsW(
            &GUID_DEVCLASS_NET,
            null_mut(),
            null_mut(),
            DIGCF_PRESENT,
        );
        if dev_info == INVALID_HANDLE_VALUE || dev_info.is_null() {
            return;
        }
        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as DWORD,
            ClassGuid: GUID {
                Data1: 0,
                Data2: 0,
                Data3: 0,
                Data4: [0; 8],
            },
            DevInst: 0,
            Reserved: 0,
        };
        let mut index = 0;
        loop {
            if SetupDiEnumDeviceInfo(dev_info, index, &mut dev_data) == FALSE {
                if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_MORE_ITEMS as _) {
                    break;
                }
                break;
            }
            index += 1;
            let hardware_id = read_dev_reg_prop(dev_info, &mut dev_data, SPDRP_HARDWAREID);
            let device_desc = read_dev_reg_prop(dev_info, &mut dev_data, SPDRP_DEVICEDESC);
            let friendly_name = read_dev_reg_prop(dev_info, &mut dev_data, SPDRP_FRIENDLYNAME);
            if !is_stale_rustdesk_wintun_adapter(
                &hardware_id,
                &device_desc,
                &friendly_name,
                &stale_overlay_names,
            ) {
                continue;
            }
            let mut remove_params = SP_REMOVEDEVICE_PARAMS {
                ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                    cbSize: std::mem::size_of::<SP_CLASSINSTALL_HEADER>() as DWORD,
                    InstallFunction: DIF_REMOVE,
                },
                Scope: DI_REMOVEDEVICE_GLOBAL,
                HwProfile: 0,
            };
            if SetupDiSetClassInstallParamsW(
                dev_info,
                &mut dev_data,
                &mut remove_params.ClassInstallHeader,
                std::mem::size_of::<SP_REMOVEDEVICE_PARAMS>() as DWORD,
            ) != FALSE
                && SetupDiCallClassInstaller(DIF_REMOVE, dev_info, &mut dev_data) != FALSE
            {
                log::warn!("Removed stale EasyTier Wintun adapter: {friendly_name}");
            } else {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    debug,
                    "Could not remove stale EasyTier Wintun adapter {friendly_name}: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        SetupDiDestroyDeviceInfoList(dev_info);
    }
}

fn cleanup_stale_easytier_blocking(force: bool) {
    let last_cleanup = LAST_STALE_CLEANUP.get_or_init(|| StdMutex::new(None));
    {
        let mut guard = last_cleanup.lock().unwrap();
        if !force {
            if let Some(prev) = *guard {
                if prev.elapsed() < STALE_CLEANUP_MIN_INTERVAL {
                    return;
                }
            }
        }
        *guard = Some(StdInstant::now());
    }

    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessRefreshKind::new());
    let processes: Vec<ProcessSnapshot> = sys
        .processes()
        .iter()
        .map(|(pid, proc)| ProcessSnapshot {
            pid: pid.as_u32(),
            parent_pid: proc.parent().map(|p| p.as_u32()),
            name: proc.name().to_owned(),
            cmd: proc.cmd().to_vec(),
            start_time: proc.start_time(),
        })
        .collect();
    let active_pids = active_children().lock().unwrap().clone();
    let current_exe_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let stale_pids = find_stale_easytier_pids(
        &processes,
        &active_pids,
        std::process::id(),
        &current_exe_name,
        cfg!(unix),
    );
    let killed_any = !stale_pids.is_empty();
    let stale_set: HashSet<u32> = stale_pids.iter().copied().collect();
    for pid in stale_pids {
        if let Some(proc) = sys.process(Pid::from_u32(pid)) {
            let _ = proc.kill();
        }
        terminate_pid(pid);
        log::warn!("Cleaned up stale EasyTier process pid={pid}");
    }
    #[cfg(target_os = "windows")]
    {
        if killed_any {
            std::thread::sleep(Duration::from_millis(150));
        }
        let has_live_easytier = processes.iter().any(|proc| {
            is_rustdesk_easytier_process(&proc.name, &proc.cmd) && !stale_set.contains(&proc.pid)
        });
        cleanup_windows_wintun_adapters(&[], !has_live_easytier);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (killed_any, stale_set);
    }
}

async fn cleanup_stale_easytier_async(force: bool) {
    let _ = tokio::task::spawn_blocking(move || cleanup_stale_easytier_blocking(force)).await;
}

struct PendingIncomingGuard {
    initiator_id: String,
    offer_id: String,
}

impl PendingIncomingGuard {
    fn register(initiator_id: &str, offer_id: &str) -> (Self, Arc<Notify>) {
        let cancel = Arc::new(Notify::new());
        {
            let mut pending = pending_incoming().lock().unwrap();
            if let Some((old_offer_id, old_cancel)) = pending.get(initiator_id) {
                if old_offer_id != offer_id {
                    old_cancel.notify_waiters();
                }
            }
            pending.insert(
                initiator_id.to_owned(),
                (offer_id.to_owned(), cancel.clone()),
            );
        }
        (
            Self {
                initiator_id: initiator_id.to_owned(),
                offer_id: offer_id.to_owned(),
            },
            cancel,
        )
    }
}

impl Drop for PendingIncomingGuard {
    fn drop(&mut self) {
        let mut pending = pending_incoming().lock().unwrap();
        if pending
            .get(&self.initiator_id)
            .is_some_and(|(id, _)| id == &self.offer_id)
        {
            pending.remove(&self.initiator_id);
        }
    }
}

impl Coordinator {
    fn build_http_client() -> ResultType<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(4))
            .build()?)
    }

    fn rebuild_http_client(&mut self) {
        if let Ok(http) = Self::build_http_client() {
            self.http = http;
        }
    }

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
        let http = Self::build_http_client()?;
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

    fn launch(
        &self,
        offer: &Offer,
        ip: Ipv4Addr,
        extra_args: &[&str],
    ) -> ResultType<EasyTierProcess> {
        let (a, b) = (u32::from(offer.initiator_ip), u32::from(offer.target_ip));
        if a & 3 != 1
            || a.checked_add(1) != Some(b)
            || offer.initiator_ip.octets()[..2] != [10, 231]
            || !is_hex(&offer.offer_id, 32)
            || !is_hex(&offer.network_secret, 64)
        {
            bail!("Invalid EasyTier session configuration");
        }
        let name = format!("{INSTANCE_PREFIX}{}", offer.offer_id);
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
        let child = spawn_bound_child(command).context("Could not start EasyTier")?;
        Ok(EasyTierProcess::new(child, name))
    }
}

fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn check_process(child: &mut EasyTierProcess) -> ResultType<()> {
    if let Some(status) = child.try_wait()? {
        bail!("EasyTier stopped before connecting ({status})");
    }
    Ok(())
}

pub(crate) async fn after_native_attempt(
    peer: &str,
    key: &str,
    result: ConnectionResult,
) -> (Option<EasyTierProcess>, ConnectionResult) {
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
) -> ResultType<(EasyTierProcess, Stream, Option<Vec<u8>>)> {
    let coordinator = Coordinator::new()?;
    let cli = coordinator.executable.with_file_name(CLI_EXECUTABLE);
    if !cli.is_file() {
        bail!("EasyTier fallback is unavailable: {CLI_EXECUTABLE} is missing");
    }
    cleanup_stale_easytier_async(false).await;
    for attempt in 1..=MAX_CONNECT_ATTEMPTS {
        match connect_once(&coordinator, &cli, &target, key, signed_peer).await {
            Ok(conn) => return Ok(conn),
            Err(err) if !err.is::<FatalConnectError>() && attempt < MAX_CONNECT_ATTEMPTS => {
                log::warn!(
                    "EasyTier P2P connection attempt {attempt}/{MAX_CONNECT_ATTEMPTS} failed: {err:#}; retrying"
                );
                cleanup_stale_easytier_async(true).await;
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
) -> ResultType<(EasyTierProcess, Stream, Option<Vec<u8>>)> {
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
    let secured = async {
        transport.set_nodelay(true)?;
        let addr = transport.local_addr()?;
        let mut stream = Stream::from(transport, addr);
        let pk =
            Client::secure_connection(&target.id, signed_peer.to_vec(), key, &mut stream).await?;
        if !stream.is_secured() || pk.is_none() {
            return Err(FatalConnectError("EasyTier peer authentication failed".to_owned()).into());
        }
        Ok::<_, hbb_common::anyhow::Error>((stream, pk))
    }
    .await;
    match secured {
        Ok((stream, pk)) => Ok((process, stream, pk)),
        Err(err) => {
            process.shutdown().await;
            Err(err)
        }
    }
}

async fn connect_transport(
    coordinator: &Coordinator,
    cli: &std::path::Path,
    offer: &Offer,
) -> ResultType<(EasyTierProcess, TcpStream)> {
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
    .context("EasyTier did not establish a direct route in time");
    match transport {
        Ok(Ok(stream)) => Ok((process, stream)),
        Ok(Err(err)) => {
            process.shutdown().await;
            Err(err)
        }
        Err(err) => {
            process.shutdown().await;
            Err(err)
        }
    }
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

    let Ok(mut coordinator) = Coordinator::new() else {
        return;
    };
    cleanup_stale_easytier_async(true).await;
    let mut seen = HashMap::new();
    let mut last_network_gen = NETWORK_GEN.load(Ordering::Acquire);
    let mut consecutive_poll_errors: u32 = 0;
    loop {
        let notified = NETWORK_NOTIFY.notified();
        tokio::select! {
            _ = sleep(Duration::from_secs(3)) => {}
            _ = notified => {}
        }
        let current_network_gen = NETWORK_GEN.load(Ordering::Acquire);
        if current_network_gen != last_network_gen {
            last_network_gen = current_network_gen;
            coordinator.rebuild_http_client();
            consecutive_poll_errors = 0;
            tokio::spawn(cleanup_stale_easytier_async(true));
            log::info!("EasyTier coordinator refreshing after network change");
        } else if consecutive_poll_errors >= 3 {
            coordinator.rebuild_http_client();
            consecutive_poll_errors = 0;
        }
        if !accepts_incoming() {
            continue;
        }
        let inbox: Inbox = match coordinator.request("poll", serde_json::Value::Null).await {
            Ok(inbox) => {
                if consecutive_poll_errors > 0 {
                    log::info!("EasyTier coordinator reconnected");
                    consecutive_poll_errors = 0;
                }
                inbox
            }
            Err(err) => {
                consecutive_poll_errors = consecutive_poll_errors.saturating_add(1);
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

    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

async fn receive_offer(
    coordinator: &Coordinator,
    offer: &Offer,
    server: ServerPtr,
) -> ResultType<()> {
    cleanup_stale_easytier_async(false).await;
    let (pending_guard, cancel) = PendingIncomingGuard::register(&offer.initiator.id, &offer.offer_id);
    #[cfg(target_os = "macos")]
    let (transport, stream, remote) = {
        let accepted = timeout(JOIN_TIMEOUT, async {
            // macOS lo0 only configures 127.0.0.1 by default; serialize handshakes on
            // 127.0.0.1:DESKTOP_PORT and release the listener as soon as accepted.
            let _listener_guard = tokio::select! {
                guard = incoming_listener_lock().lock() => guard,
                _ = cancel.notified() => bail!("EasyTier incoming offer superseded"),
            };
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
            match incoming.accept(offer, &cancel).await {
                Ok((stream, remote)) => {
                    let IncomingTransport { process, listener } = incoming;
                    drop(listener);
                    drop(_listener_guard);
                    Ok::<_, hbb_common::anyhow::Error>((process, stream, remote))
                }
                Err(err) => {
                    incoming.shutdown().await;
                    Err(err)
                }
            }
        })
        .await;
        match accepted {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    warn,
                    "EasyTier incoming handshake failed: {err:#}"
                );
                return Err(err);
            }
            Err(_) => {
                cleanup_stale_easytier_async(true).await;
                bail!("EasyTier incoming connection timed out");
            }
        }
    };
    #[cfg(not(target_os = "macos"))]
    let (transport, stream, remote) = {
        let accepted = timeout(JOIN_TIMEOUT, async {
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
            match incoming.accept(offer, &cancel).await {
                Ok((stream, remote)) => {
                    Ok::<_, hbb_common::anyhow::Error>((incoming, stream, remote))
                }
                Err(err) => {
                    incoming.shutdown().await;
                    Err(err)
                }
            }
        })
        .await;
        match accepted {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    warn,
                    "EasyTier incoming handshake failed: {err:#}"
                );
                return Err(err);
            }
            Err(_) => {
                cleanup_stale_easytier_async(true).await;
                bail!("EasyTier incoming connection timed out");
            }
        }
    };
    drop(pending_guard);
    let session_result = async {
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
    .await;
    transport.shutdown().await;
    session_result
}

struct IncomingTransport {
    // Stop forwarding before releasing the listener's address.
    process: EasyTierProcess,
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

    async fn accept(
        &mut self,
        offer: &Offer,
        cancel: &Notify,
    ) -> ResultType<(TcpStream, SocketAddr)> {
        loop {
            let (stream, remote) = tokio::select! {
                accepted = self.listener.accept() => accepted?,
                status = self.process.wait() => {
                    bail!("EasyTier stopped before connecting ({})", status?);
                }
                _ = cancel.notified() => {
                    bail!("EasyTier incoming offer superseded");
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

    async fn shutdown(self) {
        let Self { process, listener } = self;
        process.shutdown().await;
        drop(listener);
    }
}

static UDP_NAT: AtomicI32 = AtomicI32::new(-1);
// 0 = idle (needs probe), 1 = probing, 2 = done
static NAT_PROBE_STATE: AtomicU8 = AtomicU8::new(0);

fn spawn_local_nat_probe() {
    if NAT_PROBE_STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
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
            NAT_PROBE_STATE.store(2, Ordering::Release);
        });
    if thread.is_err() {
        UDP_NAT.store(0, Ordering::Relaxed);
        NAT_PROBE_STATE.store(2, Ordering::Release);
    }
}

fn refresh_local_nat_type() {
    if NAT_PROBE_STATE
        .compare_exchange(2, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        spawn_local_nat_probe();
    }
}

pub(crate) fn local_nat_type() -> &'static str {
    spawn_local_nat_probe();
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
    use super::{
        find_stale_easytier_pids, is_stale_rustdesk_wintun_adapter, nat_label, udp_nat_from_stun,
        ProcessSnapshot,
    };
    use std::collections::HashSet;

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

    #[test]
    fn identifies_orphan_rustdesk_easytier_processes() {
        let rustdesk_cmd = vec![
            "easytier-core.exe".to_owned(),
            "--instance-name".to_owned(),
            "rustdesknext-41ea1263095398efcc9859526b03f700".to_owned(),
        ];
        let processes = vec![
            // Current RustDesk process
            ProcessSnapshot {
                pid: 7240,
                parent_pid: Some(500),
                name: "rustdesk.exe".to_owned(),
                cmd: vec!["rustdesk.exe".to_owned()],
                start_time: 200,
            },
            // Sibling RustDesk service process
            ProcessSnapshot {
                pid: 8000,
                parent_pid: Some(500),
                name: "rustdesk.exe".to_owned(),
                cmd: vec!["rustdesk.exe".to_owned(), "--server".to_owned()],
                start_time: 100,
            },
            // Orphan whose parent PID 10400 is gone (12-15 incident case)
            ProcessSnapshot {
                pid: 4036,
                parent_pid: Some(10400),
                name: "easytier-core.exe".to_owned(),
                cmd: rustdesk_cmd.clone(),
                start_time: 50,
            },
            // Orphan whose parent PID was reused by a newer process
            ProcessSnapshot {
                pid: 4037,
                parent_pid: Some(7240),
                name: "easytier-core.exe".to_owned(),
                cmd: rustdesk_cmd.clone(),
                start_time: 150,
            },
            // Live child owned by sibling RustDesk service
            ProcessSnapshot {
                pid: 9001,
                parent_pid: Some(8000),
                name: "easytier-core.exe".to_owned(),
                cmd: rustdesk_cmd.clone(),
                start_time: 180,
            },
            // Active child tracked by this process
            ProcessSnapshot {
                pid: 9002,
                parent_pid: Some(7240),
                name: "easytier-core.exe".to_owned(),
                cmd: rustdesk_cmd.clone(),
                start_time: 210,
            },
            // User's own unrelated EasyTier process
            ProcessSnapshot {
                pid: 9003,
                parent_pid: Some(1),
                name: "easytier-core.exe".to_owned(),
                cmd: vec![
                    "easytier-core.exe".to_owned(),
                    "--network-name".to_owned(),
                    "my-home-vpn".to_owned(),
                ],
                start_time: 10,
            },
        ];
        let active = HashSet::from([9002]);
        let stale = find_stale_easytier_pids(&processes, &active, 7240, "rustdesk.exe", false);
        assert_eq!(stale, vec![4036, 4037]);
    }

    #[test]
    fn matches_only_stale_rustdesk_wintun_adapters() {
        let overlay = HashSet::from(["easytier-old".to_owned()]);
        assert!(is_stale_rustdesk_wintun_adapter(
            "Wintun",
            "Wintun Userspace Tunnel",
            "rustdesknext-41ea1263",
            &HashSet::new(),
        ));
        assert!(is_stale_rustdesk_wintun_adapter(
            "Wintun",
            "Wintun Userspace Tunnel",
            "easytier-old",
            &overlay,
        ));
        assert!(!is_stale_rustdesk_wintun_adapter(
            "Wintun",
            "Wintun Userspace Tunnel",
            "FlClash",
            &overlay,
        ));
        assert!(!is_stale_rustdesk_wintun_adapter(
            "PCI\\VEN_8086",
            "Intel Ethernet",
            "rustdesknext-41ea1263",
            &overlay,
        ));
    }

    #[cfg(unix)]
    #[hbb_common::tokio::test]
    async fn shutdown_kills_and_unregisters_spawned_child() {
        let mut command = super::Command::new("sleep");
        command.arg("30").kill_on_drop(true);
        let child = super::spawn_bound_child(command).unwrap();
        let proc = super::EasyTierProcess::new(child, "rustdesknext-test".to_owned());
        let pid = proc.pid.unwrap();
        assert!(super::active_children().lock().unwrap().contains(&pid));
        proc.shutdown().await;
        assert!(!super::active_children().lock().unwrap().contains(&pid));
    }
}
