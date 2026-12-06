use hbb_common::{
    anyhow::{anyhow, bail, Context},
    ResultType,
};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    net::Ipv4Addr,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf, Prefix},
    process::Command,
    time::Duration,
};
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
        },
        Networking::WinSock::AF_INET,
        Storage::FileSystem::GetDriveTypeW,
        System::{
            Console::{
                AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
                STD_OUTPUT_HANDLE,
            },
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, PROCESS_NAME_FORMAT,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            },
            WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE},
        },
    },
};

const FLAG: &str = "--loopback-gamestream";
const USAGE: &str = "Usage:
  --loopback-gamestream probe <sunshine-pid> <sunshine.exe> [base-port]
  --loopback-gamestream stream <sunshine-pid> <sunshine.exe> <moonlight.exe> [base-port] --confirm-isolated-profile
Pass trusted, absolute local executable paths. Base port: 1029..65514, default 47989.
Confirm that the dedicated portable Moonlight profile has discovery disabled,
is paired only to this loopback host, and that its GUI is closed.
This command never pairs automatically. It verifies Sunshine TCP ownership,
not the endpoint ultimately selected by Moonlight.";
const CONFIRM_PROFILE: &str = "--confirm-isolated-profile";
pub(crate) const DEFAULT_PORT: u16 = 47989;
const MAX_SERVERINFO_BYTES: usize = 32 * 1024;
const MAX_TCP_TABLE_BYTES: u32 = 16 * 1024 * 1024;
const LOOPBACK_MARKER: &str = "<LoopbackGameStream>1</LoopbackGameStream>";

#[derive(Debug, PartialEq, Eq)]
struct Options {
    pid: u32,
    sunshine: PathBuf,
    moonlight: Option<PathBuf>,
    ports: Ports,
}

#[derive(Debug, PartialEq, Eq)]
struct Ports {
    http: u16,
    https: u16,
    rtsp: u16,
}

impl Ports {
    fn new(http: u16) -> ResultType<Self> {
        validate_base_port(http)?;
        Ok(Self {
            http,
            https: http - 5,
            rtsp: http + 21,
        })
    }
}

impl Options {
    fn parse(args: &[OsString]) -> ResultType<Self> {
        let (pid, sunshine, moonlight, http) = match args {
            [mode, pid, sunshine] if mode == OsStr::new("probe") => {
                (pid, sunshine, None, DEFAULT_PORT)
            }
            [mode, pid, sunshine, port] if mode == OsStr::new("probe") => {
                let port = decimal(port).context("Invalid GameStream base port")?;
                (pid, sunshine, None, port)
            }
            [mode, pid, sunshine, moonlight, confirm]
                if mode == OsStr::new("stream") && confirm == OsStr::new(CONFIRM_PROFILE) =>
            {
                (pid, sunshine, Some(PathBuf::from(moonlight)), DEFAULT_PORT)
            }
            [mode, pid, sunshine, moonlight, port, confirm]
                if mode == OsStr::new("stream") && confirm == OsStr::new(CONFIRM_PROFILE) =>
            {
                let port = decimal(port).context("Invalid GameStream base port")?;
                (pid, sunshine, Some(PathBuf::from(moonlight)), port)
            }
            [mode, ..] if mode == OsStr::new("stream") => {
                bail!("Stream requires explicit confirmation of a dedicated portable Moonlight profile")
            }
            _ => bail!("Expected exactly one probe or stream command"),
        };
        let pid = decimal(pid)
            .filter(|pid| *pid != 0)
            .context("Invalid Sunshine PID")?;
        Ok(Self {
            pid,
            sunshine: PathBuf::from(sunshine),
            moonlight,
            ports: Ports::new(http)?,
        })
    }
}

pub(crate) fn validate_base_port(port: u16) -> ResultType<()> {
    if !(1029..=65514).contains(&port) {
        bail!("GameStream base port must be 1029 through 65514");
    }
    Ok(())
}

pub(crate) fn decimal<T: std::str::FromStr>(value: &OsStr) -> Option<T> {
    let value = value.to_str()?;
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

pub(crate) fn dispatch() {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(FLAG)) {
        return;
    }

    // A Flutter or release executable normally has no console. Preserve redirected output.
    unsafe {
        if !has_std_handle(STD_OUTPUT_HANDLE) && !has_std_handle(STD_ERROR_HANDLE) {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    let args = args.collect::<Vec<_>>();
    let status = if matches!(args.as_slice(), [arg] if arg == OsStr::new("--help")) {
        println!("{USAGE}");
        0
    } else {
        match Options::parse(&args) {
            Ok(options) => match run(options) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("Loopback GameStream: {err:#}");
                    1
                }
            },
            Err(err) => {
                eprintln!("Loopback GameStream: {err}\n{USAGE}");
                2
            }
        }
    };
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    // This is before RustDesk initialization, including in the Flutter runner.
    std::process::exit(status);
}

unsafe fn has_std_handle(kind: windows::Win32::System::Console::STD_HANDLE) -> bool {
    unsafe { GetStdHandle(kind) }.is_ok_and(|handle| !handle.is_invalid())
}

fn run(options: Options) -> ResultType<()> {
    let Options {
        pid,
        sunshine,
        moonlight,
        ports,
    } = options;
    let sunshine = trusted_exe(&sunshine).context("Invalid trusted Sunshine executable")?;
    let moonlight = moonlight
        .as_deref()
        .map(portable_moonlight)
        .transpose()
        .context("Invalid trusted portable Moonlight executable")?;
    let process = SunshineProcess::open(pid, &sunshine)?;
    process.check_listeners(&ports)?;
    check_serverinfo(&ports)?;
    process.check_listeners(&ports)?;

    println!(
        "Verified Sunshine PID {pid}: GameStream HTTP {}, HTTPS {}, RTSP {} on 127.0.0.1.\n\
         Pairing, UDP, and playback were not checked.",
        ports.http, ports.https, ports.rtsp
    );
    let host = format!("127.0.0.1:{}", ports.http);
    if let Some(moonlight) = moonlight {
        process.check_running()?;
        let profile_dir = moonlight
            .parent()
            .context("Moonlight profile directory is missing")?;
        let child = Command::new(&moonlight)
            .current_dir(profile_dir)
            .args(["stream", host.as_str(), "Desktop"])
            .spawn()
            .context("Could not start Moonlight; confirm its path and complete pairing manually")?;
        println!(
            "Started Moonlight (PID {}); check Moonlight for the streaming result.",
            child.id()
        );
    } else {
        println!(
            "If unpaired, pair manually in dedicated portable Moonlight: Moonlight.exe pair {host}"
        );
    }
    Ok(())
}

fn is_local_disk_path(path: &Path) -> bool {
    use std::path::Component;

    let drive = match path.components().next() {
        Some(Component::Prefix(prefix)) if path.is_absolute() => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => return false,
        },
        _ => return false,
    };
    let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    let kind = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    matches!(kind, DRIVE_FIXED | DRIVE_REMOVABLE)
}

pub(crate) fn trusted_exe(path: &Path) -> ResultType<PathBuf> {
    if !is_local_disk_path(path) {
        bail!("Expected an absolute path on a local fixed or removable drive");
    }
    let canonical =
        fs::canonicalize(path).with_context(|| format!("Cannot resolve {}", path.display()))?;
    if !is_local_disk_path(&canonical)
        || !canonical.is_file()
        || !canonical
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        bail!(
            "Expected an existing .exe on a local drive: {}",
            path.display()
        );
    }
    Ok(canonical)
}

pub(crate) fn trusted_state_dir(path: &Path) -> ResultType<PathBuf> {
    if !is_local_disk_path(path) {
        bail!("Expected an absolute state directory on a local fixed or removable drive");
    }
    let canonical =
        fs::canonicalize(path).context("Cannot resolve the Sunshine state directory")?;
    if !is_local_disk_path(&canonical) || !canonical.is_dir() {
        bail!("Expected an existing Sunshine state directory on a local drive");
    }
    Ok(canonical)
}

fn portable_moonlight(path: &Path) -> ResultType<PathBuf> {
    let exe = trusted_exe(path)?;
    if !exe.with_file_name("portable.dat").is_file() {
        bail!(
            "Expected portable.dat next to Moonlight.exe; do not use your ordinary Moonlight profile"
        );
    }
    Ok(exe)
}

struct SunshineProcess {
    handle: HANDLE,
    pid: u32,
}

impl SunshineProcess {
    fn open(pid: u32, expected_image: &Path) -> ResultType<Self> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .with_context(|| format!("Could not open Sunshine PID {pid}"))?;
        let process = Self { handle, pid };
        process.check_running()?;
        let mut image = vec![0u16; 32 * 1024];
        let mut len = image.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                PWSTR(image.as_mut_ptr()),
                &mut len,
            )
        }
        .with_context(|| format!("Could not read image path for PID {pid}"))?;
        let image = image
            .get(..len as usize)
            .filter(|image| !image.is_empty())
            .context("Invalid process image path length")?;
        let image = trusted_exe(Path::new(&OsString::from_wide(image)))?;
        if image != expected_image {
            bail!(
                "PID {pid} is running {}, not the supplied trusted Sunshine image",
                image.display()
            );
        }
        Ok(process)
    }

    fn check_running(&self) -> ResultType<()> {
        let status = unsafe { WaitForSingleObject(self.handle, 0) };
        match status {
            WAIT_TIMEOUT => Ok(()),
            WAIT_OBJECT_0 => bail!("Sunshine PID {} exited", self.pid),
            _ => Err(io::Error::last_os_error()).context("Could not check Sunshine process state"),
        }
    }

    fn check_listeners(&self, ports: &Ports) -> ResultType<()> {
        self.check_running()?;
        verify_listeners(&tcp_listeners()?, self.pid, ports)?;
        self.check_running()
    }
}

impl Drop for SunshineProcess {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

pub(crate) fn verify_image(pid: u32, image: &Path) -> ResultType<()> {
    SunshineProcess::open(pid, image)?.check_running()
}

pub(crate) fn verify_receiver(
    pid: u32,
    image: &Path,
    port: u16,
    pair_only: bool,
) -> ResultType<()> {
    let process = SunshineProcess::open(pid, image)?;
    let ports = Ports::new(port)?;
    let check = || -> ResultType<()> {
        if pair_only {
            process.check_running()?;
            verify_port_owners(
                &tcp_listeners()?,
                pid,
                &[("HTTP", ports.http), ("HTTPS", ports.https)],
            )?;
            process.check_running()
        } else {
            process.check_listeners(&ports)
        }
    };
    check()?;
    check_serverinfo(&ports)?;
    check()
}

fn check_serverinfo(ports: &Ports) -> ResultType<()> {
    let response = reqwest::blocking::Client::builder()
        .no_proxy()
        .no_gzip()
        .no_zstd()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?
        .get(format!("http://127.0.0.1:{}/serverinfo", ports.http))
        .send()
        .context("Could not read the local Sunshine /serverinfo")?;
    if response.status() != reqwest::StatusCode::OK {
        bail!("Local /serverinfo returned HTTP {}", response.status());
    }
    let mut bytes = Vec::new();
    response
        .take((MAX_SERVERINFO_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    verify_serverinfo(&bytes, ports)
}

fn verify_serverinfo(bytes: &[u8], ports: &Ports) -> ResultType<()> {
    if bytes.len() > MAX_SERVERINFO_BYTES {
        bail!("Local /serverinfo response exceeds the size limit");
    }
    let body = std::str::from_utf8(bytes).context("Local /serverinfo response is not UTF-8")?;
    // This only checks the role of the already OS-verified process; it is not authentication.
    if !body.contains(LOOPBACK_MARKER) {
        bail!("Supplied Sunshine is not in loopback GameStream mode");
    }
    if body.contains("<ExternalIP")
        || !body.contains("<LocalIP>127.0.0.1</LocalIP>")
        || !body.contains(&format!("<HttpsPort>{}</HttpsPort>", ports.https))
        || !body.contains(&format!("<ExternalPort>{}</ExternalPort>", ports.http))
    {
        bail!("Local /serverinfo did not advertise the expected loopback GameStream endpoints");
    }
    Ok(())
}

fn tcp_listeners() -> ResultType<Vec<MIB_TCPROW_OWNER_PID>> {
    let mut capacity = 0;
    for _ in 0..4 {
        if capacity > MAX_TCP_TABLE_BYTES {
            bail!("Windows TCP listener table exceeds the size limit");
        }
        // The Win32 table is a DWORD count followed by the documented array of rows.
        let mut words = vec![0u32; (capacity as usize + 3) / 4];
        let table = (!words.is_empty()).then(|| words.as_mut_ptr().cast());
        let status = unsafe {
            GetExtendedTcpTable(
                table,
                &mut capacity,
                false,
                AF_INET.0 as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER.0 {
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32))
                .context("Could not query Windows IPv4 TCP listeners");
        }
        let count = *words
            .first()
            .context("Windows TCP listener table has no count")? as usize;
        let row_size = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        let available = (capacity as usize).min(words.len() * 4);
        if count > available.saturating_sub(4) / row_size {
            bail!("Windows TCP listener table is truncated");
        }
        let rows = unsafe {
            // Count and returned byte bounds are checked; every row field is a DWORD.
            std::slice::from_raw_parts(words.as_ptr().add(1).cast::<MIB_TCPROW_OWNER_PID>(), count)
        };
        return Ok(rows.to_vec());
    }
    bail!("Windows TCP listener table changed while checking Sunshine")
}

fn verify_listeners(rows: &[MIB_TCPROW_OWNER_PID], pid: u32, ports: &Ports) -> ResultType<()> {
    verify_port_owners(
        rows,
        pid,
        &[
            ("HTTP", ports.http),
            ("HTTPS", ports.https),
            ("RTSP", ports.rtsp),
        ],
    )
}

fn verify_port_owners(
    rows: &[MIB_TCPROW_OWNER_PID],
    pid: u32,
    ports: &[(&str, u16)],
) -> ResultType<()> {
    for &(name, port) in ports {
        let mut found = false;
        for row in rows {
            if u16::from_be(row.dwLocalPort as u16) != port {
                continue;
            }
            let addr = Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes());
            if addr == Ipv4Addr::LOCALHOST && row.dwOwningPid == pid && !found {
                found = true;
            } else if addr == Ipv4Addr::LOCALHOST || addr.is_unspecified() || row.dwOwningPid == pid
            {
                bail!(
                    "GameStream {name} TCP {port} has a conflicting listener at {addr} (PID {})",
                    row.dwOwningPid
                );
            }
        }
        if !found {
            bail!("Sunshine PID {pid} does not own GameStream {name} TCP 127.0.0.1:{port}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().copied().map(OsString::from).collect()
    }

    #[test]
    fn accepts_default_and_explicit_base_ports() {
        let probe = Options::parse(&args(&["probe", "42", "C:\\Sunshine.exe", "50000"])).unwrap();
        assert_eq!(
            probe.ports,
            Ports {
                http: 50000,
                https: 49995,
                rtsp: 50021,
            }
        );
        assert!(probe.moonlight.is_none());
        let mut stream_args = args(&["stream", "42", "C:\\Sunshine.exe", "C:\\Moonlight.exe"]);
        assert!(Options::parse(&stream_args).is_err());
        stream_args.push(CONFIRM_PROFILE.into());
        assert_eq!(
            Options::parse(&stream_args).unwrap().ports.http,
            DEFAULT_PORT
        );
        stream_args.insert(4, "50000".into());
        assert_eq!(Options::parse(&stream_args).unwrap().ports, probe.ports);
        assert!(Options::parse(&args(&["probe", "0", "C:\\Sunshine.exe"])).is_err());
        assert_eq!(Ports::new(1029).unwrap().https, 1024);
        assert_eq!(Ports::new(65514).unwrap().rtsp, u16::MAX);
        for invalid in ["1028", "65515"] {
            assert!(Options::parse(&args(&["probe", "42", "C:\\Sunshine.exe", invalid])).is_err());
        }
    }

    fn listener(addr: Ipv4Addr, port: u16, pid: u32) -> MIB_TCPROW_OWNER_PID {
        MIB_TCPROW_OWNER_PID {
            dwLocalAddr: u32::from_ne_bytes(addr.octets()),
            dwLocalPort: port.to_be() as u32,
            dwOwningPid: pid,
            ..Default::default()
        }
    }

    #[test]
    fn requires_same_process_on_all_exact_loopback_listeners() {
        let local = Ipv4Addr::LOCALHOST;
        let ports = Ports::new(DEFAULT_PORT).unwrap();
        let mut rows = [
            listener(local, ports.http, 42),
            listener(local, ports.https, 42),
            listener(local, ports.rtsp, 42),
            listener(Ipv4Addr::new(192, 0, 2, 1), ports.http, 99),
        ];
        assert!(verify_listeners(&rows, 42, &ports).is_ok());
        for row in [
            listener(local, ports.rtsp, 99),
            listener(Ipv4Addr::UNSPECIFIED, ports.rtsp, 42),
            listener(Ipv4Addr::new(127, 0, 0, 2), ports.rtsp, 42),
            listener(local, ports.http, 42),
        ] {
            rows[2] = row;
            assert!(verify_listeners(&rows, 42, &ports).is_err());
        }
        rows[2] = listener(local, ports.rtsp, 42);
        rows[3] = listener(Ipv4Addr::UNSPECIFIED, ports.rtsp, 99);
        assert!(verify_listeners(&rows, 42, &ports).is_err());
    }

    #[test]
    fn requires_bounded_serverinfo_with_explicit_mode() {
        let ports = Ports::new(50000).unwrap();
        let ready = format!(
            "<root>{LOOPBACK_MARKER}<LocalIP>127.0.0.1</LocalIP><HttpsPort>49995</HttpsPort>\
             <ExternalPort>50000</ExternalPort></root>"
        );
        assert!(verify_serverinfo(ready.as_bytes(), &ports).is_ok());
        assert!(verify_serverinfo(ready.replace(LOOPBACK_MARKER, "").as_bytes(), &ports).is_err());
        assert!(
            verify_serverinfo(ready.replace("127.0.0.1", "192.0.2.1").as_bytes(), &ports).is_err()
        );
        assert!(verify_serverinfo(ready.replace("49995", "47984").as_bytes(), &ports).is_err());
        let advertised_external =
            ready.replace("</root>", "<ExternalIP>192.0.2.1</ExternalIP></root>");
        assert!(verify_serverinfo(advertised_external.as_bytes(), &ports).is_err());
        let mut oversized = vec![b' '; MAX_SERVERINFO_BYTES];
        oversized.extend_from_slice(ready.as_bytes());
        assert!(verify_serverinfo(&oversized, &ports).is_err());
    }
}
