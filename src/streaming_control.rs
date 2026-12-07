//! Local-only control of the compatible resident Sunshine. Media connections never start it.
use crate::{
    loopback_gamestream::{trusted_exe, verify_image, verify_receiver},
    platform,
};
use hbb_common::{
    anyhow::{anyhow, bail, ensure, Context},
    config::LocalConfig,
    tokio::{
        self,
        io::{AsyncReadExt, AsyncWriteExt},
        net::windows::named_pipe::NamedPipeClient,
        process::{Child, Command},
        time::{sleep, timeout},
    },
    ResultType,
};
use serde_json::json;
use std::{
    env,
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, IntoRawHandle},
    },
    path::{Path, PathBuf, Prefix},
    process::Stdio,
    time::Duration,
};
use windows::Win32::{
    Foundation::{
        CloseHandle, SetHandleInformation, ERROR_PIPE_BUSY, HANDLE, HANDLE_FLAGS,
        HANDLE_FLAG_INHERIT,
    },
    Storage::FileSystem::{
        FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_WRITE_DATA, SECURITY_IDENTIFICATION,
    },
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Pipes::{GetNamedPipeServerProcessId, GetNamedPipeServerSessionId},
    },
};
use windows_service::{
    service::{ServiceAccess, ServiceState},
    service_manager::{ServiceManager, ServiceManagerAccess},
};

const PORT: u16 = 49000;
const SUN: &str = "sunshine";
const MOON: &str = "moonlight";
const SERVICE: &str = "SunshineService";
const SUN_TAG: &[u8] = b"KANADE_SUNSHINE_STREAM_IPC_V1";

const IO_LIMIT: Duration = Duration::from_secs(18);

fn setting(key: &str) -> String {
    LocalConfig::get_option_from_file(key)
}
fn local_path(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

fn expand_search_path(value: &str) -> std::ffi::OsString {
    use std::os::windows::ffi::OsStringExt;
    use windows::{core::PCWSTR, Win32::System::Environment::ExpandEnvironmentStringsW};
    if !value.contains('%') {
        return value.into();
    }
    let input: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    let size = unsafe { ExpandEnvironmentStringsW(PCWSTR(input.as_ptr()), None) };
    if size > 0 && size <= 32768 {
        let mut output = vec![0; size as usize];
        let written =
            unsafe { ExpandEnvironmentStringsW(PCWSTR(input.as_ptr()), Some(&mut output)) };
        if written > 0 && written <= size {
            return std::ffi::OsString::from_wide(&output[..written as usize - 1]);
        }
    }
    value.into()
}

fn discover(name: &str) -> Option<(PathBuf, &'static str)> {
    use winreg::{
        enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
        RegKey,
    };
    let key = match name {
        SUN => "streaming-sunshine-path",
        MOON => "streaming-moonlight-path",
        _ => return None,
    };
    let selected = setting(key);
    if !selected.is_empty() {
        return Some((PathBuf::from(selected), "manual"));
    }
    let file = format!("{name}.exe");
    let on_path = |paths: &OsStr| {
        env::split_paths(paths)
            .filter(|p| local_path(p))
            .map(|p| p.join(&file))
            .find(|p| p.is_file())
    };
    if let Some(p) = env::var_os("PATH").and_then(|v| on_path(&v)) {
        return Some((p, "path"));
    }
    // Explorer or an already-running GUI may have inherited PATH before the installer updated it.
    for (hive, subkey) in [
        (
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
        (HKEY_CURRENT_USER, "Environment"),
    ] {
        if let Some(p) = RegKey::predef(hive)
            .open_subkey(subkey)
            .ok()
            .and_then(|k| k.get_value::<String, _>("Path").ok())
            .and_then(|v| on_path(&expand_search_path(&v)))
        {
            return Some((p, "path"));
        }
    }
    if name == SUN {
        if let Ok(Some(p)) = registered_image() {
            return Some((ordinary_path(&p).ok()?, "installed"));
        }
    }
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let app = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{file}");
        if let Some(p) = RegKey::predef(hive)
            .open_subkey(app)
            .ok()
            .and_then(|k| k.get_value::<String, _>("").ok())
            .map(|v| PathBuf::from(v.trim().trim_matches('"')))
            .filter(|p| local_path(p) && p.is_file())
        {
            return Some((p, "installed"));
        }
    }
    installed_in(
        name,
        ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
            .iter()
            .filter_map(env::var_os)
            .map(PathBuf::from),
    )
    .map(|p| (p, "installed"))
}

fn installed_in(name: &str, roots: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let relative = match name {
        MOON => "Moonlight Game Streaming/Moonlight.exe",
        SUN => "Sunshine/sunshine.exe",
        _ => return None,
    };
    roots
        .into_iter()
        .filter(|p| local_path(p))
        .map(|p| p.join(relative))
        .find(|p| p.is_file())
}

fn configured(name: &str) -> Option<PathBuf> {
    discover(name).map(|(path, _)| path)
}
// Ability marker, not a signature. Never execute a discovered program to identify its role.
fn has_marker(path: &Path, tag: &[u8]) -> ResultType<bool> {
    let mut f = File::open(path)?;
    ensure!(
        f.metadata()?.len() <= 256 * 1024 * 1024,
        "Executable too large"
    );
    let mut buf = vec![0; 65536 + tag.len()];
    let mut keep = 0;
    loop {
        let n = f.read(&mut buf[keep..])?;
        if n == 0 {
            return Ok(false);
        }
        let end = keep + n;
        if buf[..end].windows(tag.len()).any(|x| x == tag) {
            return Ok(true);
        }
        keep = (tag.len() - 1).min(end);
        buf.copy_within(end - keep..end, 0);
    }
}
fn compatible(path: &Path, tag: &[u8]) -> ResultType<PathBuf> {
    let p = trusted_exe(path)?;
    ensure!(
        has_marker(&p, tag)?,
        "Selected program does not support RustDesk streaming"
    );
    Ok(p)
}
fn ordinary() -> ResultType<()> {
    ensure!(
        !platform::is_elevated(None)?
            && !platform::is_process_running_as_system(std::process::id())?,
        "Open streaming settings as the ordinary desktop user"
    );
    Ok(())
}
#[derive(Debug)]
pub(crate) struct SunshineServiceNotRegistered;

impl SunshineServiceNotRegistered {
    pub(crate) const TAG: &'static str = "streaming_sunshine_service_required";
}
impl std::fmt::Display for SunshineServiceNotRegistered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Compatible Sunshine service is not registered")
    }
}
impl std::error::Error for SunshineServiceNotRegistered {}

fn broker_exe() -> ResultType<PathBuf> {
    let exe = if platform::is_process_running_as_system(std::process::id())? {
        registered_image()?.ok_or(SunshineServiceNotRegistered)?
    } else {
        ordinary()?;
        configured(SUN)
            .context("Select the compatible Sunshine executable in Streaming settings")?
    };
    compatible(&exe, SUN_TAG)
}
// HKLM's SCM registration, never the current user's PATH or registry. Only the known package layout.
fn registered_image() -> ResultType<Option<PathBuf>> {
    use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};
    let svc = match RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SYSTEM\CurrentControlSet\Services\SunshineService")
    {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("Cannot read Sunshine Service registration"),
    };
    let raw: String = svc
        .get_value("ImagePath")
        .context("Cannot read Sunshine Service executable path")?;
    let raw = raw.trim();
    let path = Path::new(
        raw.strip_prefix('"')
            .and_then(|p| p.strip_suffix('"'))
            .unwrap_or(raw),
    );
    ensure!(
        path.is_absolute() && path.ends_with("tools/sunshinesvc.exe"),
        "Unexpected Sunshine service registration"
    );
    Ok(Some(trusted_exe(
        &path
            .parent()
            .and_then(Path::parent)
            .context("Invalid service layout")?
            .join("sunshine.exe"),
    )?))
}
#[derive(Debug, PartialEq, Eq)]
enum BrokerPipeUnavailable {
    NotFound,
    Busy,
}

impl std::fmt::Display for BrokerPipeUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFound => "Sunshine broker is not ready in this console session",
            Self::Busy => "Sunshine broker pipe is busy; try again",
        })
    }
}
impl std::error::Error for BrokerPipeUnavailable {}

fn broker_pipe_open_error(error: io::Error) -> hbb_common::anyhow::Error {
    if error.kind() == io::ErrorKind::NotFound {
        BrokerPipeUnavailable::NotFound.into()
    } else if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) {
        BrokerPipeUnavailable::Busy.into()
    } else {
        hbb_common::anyhow::Error::new(error).context("Cannot open the Sunshine broker pipe")
    }
}

fn open_pipe(exe: &Path) -> ResultType<(NamedPipeClient, u32)> {
    let session = platform::get_current_process_session_id()
        .filter(|s| *s != 0)
        .context("No interactive session")?;
    ensure!(
        platform::is_physical_console_session() == Some(true),
        "Physical console required"
    );
    let file = OpenOptions::new()
        .access_mode(FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OVERLAPPED.0)
        .security_qos_flags(SECURITY_IDENTIFICATION.0)
        .open(format!(r"\\.\pipe\Kanademote.Sunshine.Stream.v1.{session}"))
        .map_err(broker_pipe_open_error)?;
    let h = HANDLE(file.as_raw_handle());
    let (mut pid, mut sid) = (0, 0);
    unsafe {
        GetNamedPipeServerProcessId(h, &mut pid)
            .context("Cannot identify the Sunshine broker process")?;
        GetNamedPipeServerSessionId(h, &mut sid)
            .context("Cannot identify the Sunshine broker session")?;
    }
    ensure!(
        sid == session && pid != 0,
        "Unexpected Sunshine broker session"
    );
    if platform::is_process_running_as_system(std::process::id())? {
        ensure!(
            platform::is_process_running_as_system(pid)?,
            "System RustDesk requires an installed Sunshine broker"
        );
    }
    verify_image(pid, exe).context("Cannot verify the running Sunshine broker executable")?;
    Ok((
        unsafe { NamedPipeClient::from_raw_handle(file.into_raw_handle()) }
            .context("Cannot initialize the Sunshine broker pipe")?,
        pid,
    ))
}
fn parse_ready(line: &str) -> ResultType<(u32, u16)> {
    let mut words = line.split(' ');
    ensure!(words.next() == Some("KDS1"), "Invalid Sunshine response");
    if line == "KDS1 ERROR BAD_REQUEST" {
        return Err(BrokerBadRequest.into());
    }
    if words.next() != Some("READY") {
        let reason = words
            .next()
            .filter(|s| s.len() <= 48 && s.bytes().all(|c| c.is_ascii_uppercase() || c == b'_'))
            .unwrap_or("INVALID_RESPONSE");
        bail!("Sunshine: {reason}")
    }
    let pid = words.next().context("Missing worker identity")?.parse()?;
    let port = words.next().context("Missing worker port")?.parse()?;
    ensure!(
        pid != 0 && words.next().is_none(),
        "Invalid worker identity"
    );
    Ok((pid, port))
}
async fn exchange(request: &str, listener: bool) -> ResultType<(NamedPipeClient, u32, u16)> {
    let exe = tokio::task::spawn_blocking(broker_exe).await??;
    timeout(IO_LIMIT, async {
        let (mut stream, broker) = open_pipe(&exe)?;
        stream
            .write_all(format!("KDS1 {request}\n").as_bytes())
            .await
            .context("Cannot send the request to the Sunshine broker")?;
        // No buffered reader: the first RDM1 header immediately follows READY on this same handle.
        let mut bytes = Vec::new();
        loop {
            let b = stream
                .read_u8()
                .await
                .context("Cannot read the Sunshine broker response")?;
            if b == b'\n' {
                break;
            }
            ensure!(
                bytes.len() < 127 && (b.is_ascii_graphic() || b == b' '),
                "Invalid Sunshine reply"
            );
            bytes.push(b)
        }
        let (pid, port) = parse_ready(std::str::from_utf8(&bytes)?)?;
        if listener {
            ensure!(port == PORT, "Unexpected loopback port");
            let pairing = request == "PAIR";
            tokio::task::spawn_blocking(move || verify_receiver(pid, &exe, port, pairing))
                .await?
                .context("Cannot verify the local Sunshine worker and listeners")?;
        } else {
            ensure!(port == 0, "Unexpected broker reply");
            if request == "STATUS" || request.starts_with("PIN ") {
                ensure!(pid == broker, "Incorrect broker identity");
            }
        }
        Ok((stream, pid, port))
    })
    .await
    .context("Sunshine did not become ready")?
}
#[derive(Debug)]
struct BrokerBadRequest;
impl std::fmt::Display for BrokerBadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sunshine: BAD_REQUEST")
    }
}
impl std::error::Error for BrokerBadRequest {}

pub(crate) async fn open_ingest() -> ResultType<(NamedPipeClient, u32, u16)> {
    exchange("INGEST", true).await
}

pub(crate) async fn open_ingest_input() -> ResultType<(NamedPipeClient, u32, u16, bool)> {
    match exchange("INGEST_INPUT", true).await {
        Ok((pipe, pid, port)) => Ok((pipe, pid, port, true)),
        Err(e) if e.is::<BrokerBadRequest>() => {
            let (pipe, pid, port) = open_ingest().await?;
            Ok((pipe, pid, port, false))
        }
        Err(e) => Err(e),
    }
}
pub(crate) async fn open_capture(display_name: &str) -> ResultType<NamedPipeClient> {
    let n = display_name
        .strip_prefix(r"\\.\DISPLAY")
        .context("Unknown display name")?;
    ensure!(
        !n.is_empty()
            && n.len() <= 2
            && !n.starts_with('0')
            && n.bytes().all(|c| c.is_ascii_digit()),
        "Invalid primary display number"
    );
    Ok(exchange(&format!("CAPTURE {n}"), false).await?.0)
}
fn ordinary_path(path: &Path) -> ResultType<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let p: Vec<_> = path.as_os_str().encode_wide().collect();
    let prefix: Vec<_> = OsStr::new(r"\\?\").encode_wide().collect();
    let normal: PathBuf =
        std::ffi::OsString::from_wide(p.strip_prefix(prefix.as_slice()).unwrap_or(&p)).into();
    ensure!(trusted_exe(&normal)? == path, "Image identity changed");
    Ok(normal)
}
#[derive(Clone, Copy, PartialEq)]
enum PlayerAction {
    Pair,
    Stream,
    List,
}

fn moonlight_args(action: PlayerAction, port: u16) -> Vec<String> {
    let verb = match action {
        PlayerAction::Pair => "pair",
        PlayerAction::Stream => "stream",
        PlayerAction::List => "list",
    };
    let mut args = vec![verb.to_owned(), format!("127.0.0.1:{port}")];
    if action == PlayerAction::Stream {
        args.extend(
            [
                "Desktop",
                "--720",
                "--fps",
                "30",
                "--bitrate",
                "8000",
                "--video-codec",
                "H.264",
                "--no-hdr",
                "--no-yuv444",
                "--audio-config",
                "stereo",
                "--display-mode",
                "windowed",
                "--no-quit-after",
            ]
            .map(str::to_owned),
        );
    }
    args
}

async fn player(pid: u32, port: u16, action: PlayerAction) -> ResultType<Child> {
    let exe = tokio::task::spawn_blocking(move || {
        ordinary()?;
        verify_receiver(pid, &broker_exe()?, port, action != PlayerAction::Stream)?;
        let exe = configured(MOON).context("Select Moonlight in Streaming settings")?;
        ordinary_path(&trusted_exe(&exe)?)
    })
    .await??;
    let mut c = Command::new(&exe);
    c.current_dir(exe.parent().context("Missing Moonlight directory")?)
        .args(moonlight_args(action, port));
    Ok(c.stdin(Stdio::null())
        .stdout(if action == PlayerAction::List {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?)
}
pub(crate) async fn launch_player(pid: u32, port: u16) -> ResultType<Child> {
    player(pid, port, PlayerAction::Stream).await
}

async fn confirm_pair(pid: u32, port: u16) -> ResultType<()> {
    // Stock Moonlight can exit successfully after dismissing an error dialog. Its
    // list command instead requires a paired client and fetches the HTTPS app list.
    let output = timeout(
        Duration::from_secs(40),
        player(pid, port, PlayerAction::List)
            .await?
            .wait_with_output(),
    )
    .await
    .context("Moonlight pairing check timed out")??;
    ensure!(
        output.status.success()
            && output
                .stdout
                .split(|b| *b == b'\n')
                .any(|line| line.strip_suffix(b"\r").unwrap_or(line) == b"Desktop"),
        "Moonlight did not confirm pairing with the local desktop"
    );
    Ok(())
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
fn existing_host() -> ResultType<bool> {
    let snap = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?);
    let mut entry = PROCESSENTRY32W::default();
    entry.dwSize = std::mem::size_of_val(&entry) as u32;
    unsafe { Process32FirstW(snap.0, &mut entry) }?;
    loop {
        let end = entry
            .szExeFile
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(entry.szExeFile.len());
        if String::from_utf16_lossy(&entry.szExeFile[..end]).eq_ignore_ascii_case("sunshine.exe") {
            return Ok(true);
        }
        if let Err(e) = unsafe { Process32NextW(snap.0, &mut entry) } {
            if e.code() == windows::core::HRESULT::from_win32(18) {
                return Ok(false);
            }
            return Err(e.into());
        }
    }
}
fn service_start_error(error: windows_service::Error) -> hbb_common::anyhow::Error {
    let message = match &error {
        windows_service::Error::Winapi(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            "Starting Sunshine Service requires permission. Start it from Windows Services as an administrator, then retry."
        }
        _ => "Cannot start Sunshine Service",
    };
    hbb_common::anyhow::Error::new(error).context(message)
}

async fn wait_for_broker() -> ResultType<()> {
    timeout(Duration::from_secs(15), async {
        loop {
            match exchange("STATUS", false).await {
                Ok(_) => return Ok(()),
                Err(e) if e.is::<BrokerPipeUnavailable>() => {
                    sleep(Duration::from_millis(350)).await;
                }
                Err(e) => return Err(e),
            }
        }
    })
    .await
    .context("Sunshine did not report ready in this console session; check that its broker is running and the console is unlocked")?
}

// Serialize the explicit start action across UI processes. Kept until the broker is ready.
async fn manual_start() -> ResultType<()> {
    use winapi::um::{
        errhandlingapi::{GetLastError, SetLastError},
        synchapi::CreateMutexW,
    };
    ordinary()?;
    ensure!(
        setting("streaming-manual-start") == "Y",
        "Manual start is disabled"
    );
    let name: Vec<u16> = r"Local\Kanademote.RustDesk.Stream.Start.v1"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let handle = unsafe {
        SetLastError(0);
        CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr())
    };
    let error = unsafe { GetLastError() };
    ensure!(!handle.is_null(), "Cannot acquire startup lock");
    let _guard = OwnedHandle(HANDLE(handle.cast()));
    ensure!(error != 183, "Startup already in progress");
    match exchange("STATUS", false).await {
        Ok(_) => return Ok(()),
        Err(e) => match e.downcast_ref::<BrokerPipeUnavailable>() {
            Some(BrokerPipeUnavailable::NotFound) => (),
            Some(BrokerPipeUnavailable::Busy) => return wait_for_broker().await,
            None => return Err(e),
        },
    }
    let exe = ordinary_path(&broker_exe()?)?;
    if let Some(installed) = registered_image()? {
        ensure!(
            installed == trusted_exe(&exe)?,
            "Another Sunshine installation owns the service"
        );
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .context("Cannot connect to Windows Service Control Manager")?;
        let svc = manager
            .open_service(SERVICE, ServiceAccess::QUERY_STATUS)
            .context("Cannot open Sunshine Service for status")?;
        match svc
            .query_status()
            .context("Cannot query Sunshine Service status")?
            .current_state
        {
            ServiceState::Stopped => {
                ensure!(
                    !existing_host()?,
                    "Another Sunshine host is already running"
                );
                let starter = manager
                    .open_service(SERVICE, ServiceAccess::START)
                    .map_err(service_start_error)?;
                starter.start::<&OsStr>(&[]).map_err(service_start_error)?;
            }
            ServiceState::Running | ServiceState::StartPending => (),
            _ => bail!("Sunshine service is busy"),
        }
    } else {
        ensure!(
            !existing_host()?,
            "Another Sunshine host is already running; it was not stopped"
        );
        // Flutter waits for EOF on the control CLI's pipes. The resident must not inherit them.
        for kind in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            if let Ok(handle) = unsafe { GetStdHandle(kind) } {
                if !handle.is_invalid() {
                    unsafe {
                        SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))
                    }?;
                }
            }
        }
        std::process::Command::new(&exe)
            .arg("--rustdesk-client")
            .arg(env::current_exe()?)
            .current_dir(exe.parent().context("Missing installation directory")?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    wait_for_broker().await
}
fn report(v: serde_json::Value) -> ResultType<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{v}")?;
    out.flush()?;
    Ok(())
}
async fn command(op: &str) -> ResultType<()> {
    ordinary()?;
    match op {
        "paths" => {
            let resolve = |n| {
                let found = discover(n);
                let source = found.as_ref().map(|(_, source)| *source);
                let path = found.map(|(path, _)| path);
                let supported = path.as_ref().is_some_and(|p| {
                    if n == SUN {
                        compatible(p, SUN_TAG).is_ok()
                    } else {
                        trusted_exe(p).is_ok()
                    }
                });
                json!({"path":path,"source":source,"compatible":supported})
            };
            return report(json!({"ok":true,"sunshine":resolve(SUN),"moonlight":resolve(MOON)}));
        }
        "status" => {
            exchange("STATUS", false).await?;
        }
        "start" => manual_start().await?,
        "pair" => {
            let (_lease, pid, port) = exchange("PAIR", true).await?;
            let mut child = player(pid, port, PlayerAction::Pair).await?;
            report(json!({"ok":true,"event":"pin"}))?;
            let mut input = tokio::io::stdin();
            let mut pin = [0u8; 5];
            tokio::select! {r=timeout(Duration::from_secs(240),input.read_exact(&mut pin))=>{r.context("Pairing expired")??;},_=child.wait()=>bail!("Moonlight closed before PIN confirmation")};
            ensure!(
                pin[4] == 10 && pin[..4].iter().all(u8::is_ascii_digit),
                "Invalid pairing PIN"
            );
            exchange(&format!("PIN {}", std::str::from_utf8(&pin[..4])?), false).await?;
            let status = timeout(Duration::from_secs(60), child.wait())
                .await
                .context("Pairing timed out")??;
            ensure!(status.success(), "Moonlight pairing failed");
            confirm_pair(pid, port).await?;
        }
        _ => bail!("Unknown streaming command"),
    }
    report(json!({"ok":true}))
}
pub(crate) fn dispatch() {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new("--streaming-control")) {
        return;
    }
    let op = args.next();
    let result: ResultType<()> = (|| {
        ensure!(args.next().is_none(), "Unexpected command arguments");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let op = op.as_deref().and_then(OsStr::to_str).unwrap_or("");
        let result = rt.block_on(command(op));
        if op == "pair" {
            // A timed-out or abandoned PIN read can still block on stdin. The
            // command has dropped its lease and child; this helper exits below.
            rt.shutdown_background();
        }
        result
    })();
    if let Err(e) = result {
        let _ = report(json!({"ok":false,"error":e.to_string()}));
        std::process::exit(1)
    }
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_an_exact_unknown_request_reply_allows_a_video_only_retry() {
        assert!(parse_ready("KDS1 ERROR BAD_REQUEST")
            .unwrap_err()
            .is::<BrokerBadRequest>());
        for reply in [
            "KDS1 ERROR DENIED",
            "KDS1 ERROR PIPE_BUSY",
            "KDS1 ERROR BAD_REQUEST extra",
            "KDS1 OTHER BAD_REQUEST",
        ] {
            assert!(!parse_ready(reply).unwrap_err().is::<BrokerBadRequest>());
        }
    }

    #[test]
    fn finds_standard_installation_when_path_is_empty() {
        let root =
            std::env::temp_dir().join(format!("rustdesk-stream-detect-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        for (kind, dir, exe) in [
            (SUN, "Sunshine", "sunshine.exe"),
            (MOON, "Moonlight Game Streaming", "Moonlight.exe"),
        ] {
            let bin = root.join(dir).join(exe);
            std::fs::create_dir(root.join(dir)).unwrap();
            std::fs::write(&bin, b"test only").unwrap();
            assert_eq!(
                installed_in(kind, [PathBuf::from("."), root.clone()]),
                Some(bin)
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stock_moonlight_uses_public_cli_with_the_verified_loopback_target() {
        assert_eq!(
            moonlight_args(PlayerAction::Pair, PORT),
            ["pair", "127.0.0.1:49000"]
        );
        assert_eq!(
            moonlight_args(PlayerAction::List, PORT),
            ["list", "127.0.0.1:49000"]
        );
        let args = moonlight_args(PlayerAction::Stream, PORT);
        assert_eq!(&args[..3], ["stream", "127.0.0.1:49000", "Desktop"]);
        assert!(
            args.contains(&"--720".to_owned())
                && !args.iter().any(|arg| arg.starts_with("--rustdesk-"))
        );
    }

    #[test]
    fn only_missing_and_busy_broker_pipes_are_temporary() {
        for (error, expected) in [
            (
                io::Error::from(io::ErrorKind::NotFound),
                BrokerPipeUnavailable::NotFound,
            ),
            (
                io::Error::from_raw_os_error(ERROR_PIPE_BUSY.0 as i32),
                BrokerPipeUnavailable::Busy,
            ),
        ] {
            assert_eq!(
                broker_pipe_open_error(error).downcast_ref::<BrokerPipeUnavailable>(),
                Some(&expected)
            );
        }
        let denied = broker_pipe_open_error(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(!denied.is::<BrokerPipeUnavailable>());
        assert_eq!(denied.to_string(), "Cannot open the Sunshine broker pipe");
    }

    #[test]
    fn stopped_service_start_denial_points_to_windows_services() {
        let denied = service_start_error(windows_service::Error::Winapi(io::Error::from(
            io::ErrorKind::PermissionDenied,
        )));
        assert!(denied
            .to_string()
            .contains("Windows Services as an administrator"));
        let other = service_start_error(windows_service::Error::Winapi(io::Error::from(
            io::ErrorKind::NotFound,
        )));
        assert_eq!(other.to_string(), "Cannot start Sunshine Service");
    }

    #[test]
    fn accepts_only_one_complete_local_ready_response() {
        assert_eq!(parse_ready("KDS1 READY 123 49000").unwrap(), (123, 49000));
        for bad in [
            "KDS1 READY 0 49000",
            "KDS1 READY 12 99000",
            "KDS1 READY 123 1 extra",
            "KDS1 ERROR BUSY",
        ] {
            assert!(parse_ready(bad).is_err());
        }
    }
}
