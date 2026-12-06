//! Connection-private desktop capture: no listener or shared video service.
use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, Message, VideoFrame};
use hbb_common::{
    anyhow::{bail, ensure},
    tokio::io::{AsyncRead, AsyncReadExt},
    ResultType,
};

const MAX_AU: usize = 4 * 1024 * 1024;

async fn read_frame(input: &mut (impl AsyncRead + Unpin), display: i32) -> ResultType<Message> {
    let mut h = [0u8; 16];
    input.read_exact(&mut h).await?;
    ensure!(
        &h[..4] == b"RDM1" && h[4] == 1 && h[5] <= 1 && h[6..8] == [0, 0],
        "Invalid capture header"
    );
    let size = u32::from_le_bytes(h[8..12].try_into()?) as usize;
    ensure!(
        (1..=MAX_AU).contains(&size),
        "Invalid capture payload length"
    );
    let pts = u32::from_le_bytes(h[12..16].try_into()?);
    let key = h[5] == 1;
    let mut data = vec![0; size];
    input.read_exact(&mut data).await?;
    ensure!(
        data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]),
        "Expected Annex B capture"
    );
    let (mut sps, mut pps, mut picture) = (false, false, false);
    for prefix in data.windows(4).filter(|p| p[..3] == [0, 0, 1]) {
        match prefix[3] & 31 {
            7 => sps = true,
            8 => pps = true,
            5 if key && sps && pps => picture = true,
            1 if !key => picture = true,
            1..=5 => bail!("Invalid H264 capture restart"),
            _ => (),
        }
    }
    ensure!(picture, "Missing capture picture");
    let mut vf = VideoFrame {
        display,
        ..Default::default()
    };
    vf.set_h264s(EncodedVideoFrames {
        frames: vec![EncodedVideoFrame {
            data: data.into(),
            key,
            pts: pts.into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let mut msg = Message::new();
    msg.set_video_frame(vf);
    Ok(msg)
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(super) use desktop::Capture;

#[cfg(all(windows, target_arch = "x86_64"))]
mod desktop {
    use super::read_frame;
    use crate::{
        loopback_gamestream::trusted_exe,
        platform, privacy_mode,
        server::{
            connection::{ConnInner, Connection},
            display_service, Server, Subscriber,
        },
    };
    use base::message_proto::{DisplayInfo, Message};
    use hbb_common::{
        anyhow::{ensure, Context},
        config::Config,
        log,
        tokio::{
            self, net::windows::named_pipe::NamedPipeClient, process::Command, sync::mpsc,
            task::JoinHandle, time,
        },
        ResultType,
    };
    use std::{
        env,
        path::PathBuf,
        process::Stdio,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::Duration,
    };
    use winapi::um::{
        securitybaseapi::{CheckTokenMembership, CreateWellKnownSid},
        winbase::CREATE_NO_WINDOW,
        winnt::WinInteractiveSid,
        winuser::{
            CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_READOBJECTS,
            UOI_NAME,
        },
    };

    const PEER: &str = "RUSTDESK_CAPTURE_PEER";
    const EXE: &str = "RUSTDESK_CAPTURE_SUNSHINE";
    const STREAMING_POLICY: &str = "streaming-allow-capture";

    fn exact_installed_server() -> bool {
        use windows_service::{
            service::{ServiceAccess, ServiceState},
            service_manager::{ServiceManager, ServiceManagerAccess},
        };
        if !crate::is_server() || !std::env::args_os().skip(1).eq(["--server"]) {
            return false;
        }
        let installed_image = || -> ResultType<PathBuf> {
            let scm = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
            let service = scm.open_service(
                crate::get_app_name(),
                ServiceAccess::QUERY_CONFIG | ServiceAccess::QUERY_STATUS,
            )?;
            ensure!(
                service.query_status()?.current_state == ServiceState::Running,
                "RustDesk service is not running"
            );
            let config = service.query_config()?;
            let command = config
                .executable_path
                .to_str()
                .context("Invalid service command")?;
            // The installer registers this exact form; never use PATH or a user config.
            let image = command
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix("\" --service"))
                .context("Unexpected RustDesk service command")?;
            let image = std::path::Path::new(image);
            ensure!(
                image.is_absolute(),
                "RustDesk service image must be absolute"
            );
            Ok(std::fs::canonicalize(image)?)
        };
        matches!((installed_image(), std::env::current_exe().and_then(std::fs::canonicalize)), (Ok(installed), Ok(running)) if running == installed)
    }

    fn negotiated_process() -> bool {
        match platform::is_process_running_as_system(std::process::id()) {
            Ok(false) => interactive_process(),
            Ok(true) => exact_installed_server(),
            _ => false,
        }
    }

    fn interactive_process() -> bool {
        let mut sid = [0u32; 17]; // SECURITY_MAX_SID_SIZE = 68 bytes.
        let mut size = std::mem::size_of_val(&sid) as u32;
        let mut member = 0;
        let interactive = unsafe {
            CreateWellKnownSid(
                WinInteractiveSid,
                std::ptr::null_mut(),
                sid.as_mut_ptr().cast(),
                &mut size,
            ) != 0
                && CheckTokenMembership(std::ptr::null_mut(), sid.as_mut_ptr().cast(), &mut member)
                    != 0
                && member != 0
        };
        interactive
            && matches!(platform::is_elevated(None), Ok(false))
            && matches!(
                platform::is_process_running_as_system(std::process::id()),
                Ok(false)
            )
    }

    fn unlocked_desktop() -> bool {
        extern "C" {
            fn get_session_flags(session_id: u32) -> u32;
        }
        let Some(sid) = platform::get_current_process_session_id() else {
            return false;
        };
        if sid == 0
            || platform::is_physical_console_session() != Some(true)
            || unsafe { get_session_flags(sid) } != 1
            || privacy_mode::is_in_privacy_mode()
        {
            return false;
        }
        unsafe {
            let desktop = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
            if desktop.is_null() {
                return false;
            }
            let mut name = [0u16; 32];
            let mut bytes = 0;
            let ok = GetUserObjectInformationW(
                desktop.cast(),
                UOI_NAME as i32,
                name.as_mut_ptr().cast(),
                std::mem::size_of_val(&name) as _,
                &mut bytes,
            ) != 0;
            CloseDesktop(desktop);
            ok && bytes == 16 && name[..8].iter().copied().eq("Default\0".encode_utf16())
        }
    }

    #[derive(Clone)]
    struct Source {
        index: usize,
        name: String,
        negotiated: bool,
    }

    fn primary(d: &DisplayInfo) -> bool {
        d.online && d.x == 0 && d.y == 0 && d.width > 0 && d.height > 0 && !d.name.is_empty()
    }

    impl Source {
        fn allowed(&self) -> bool {
            display_service::get_display_info(self.index)
                .is_some_and(|d| primary(&d) && d.name == self.name)
                && unlocked_desktop()
                && (!self.negotiated || Capture::policy_enabled())
        }
    }

    enum Launch {
        Legacy(PathBuf),
        Negotiated(NamedPipeClient),
    }

    pub(in crate::server::connection) struct Capture {
        source: Source,
        launch: Option<(Launch, mpsc::Sender<Message>)>,
        frames: mpsc::Receiver<Message>,
        live: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl Capture {
        pub(in crate::server::connection) fn selected(conn: &Connection) -> bool {
            conn.authorized
                && conn.is_authed_remote_conn()
                && !conn.from_switch
                && !conn.requested_streaming()
                && !conn.lr.my_id.is_empty()
                && env::var(PEER).is_ok_and(|id| id == conn.lr.my_id)
        }

        pub(in crate::server::connection) async fn prepare(
            index: usize,
            display: Option<&DisplayInfo>,
        ) -> ResultType<Self> {
            let d = display
                .filter(|d| primary(d))
                .context("No matching primary display")?;
            let source = Source {
                index,
                name: d.name.clone(),
                negotiated: false,
            };
            let exe = PathBuf::from(env::var_os(EXE).context("Missing local Sunshine path")?);
            let exe = tokio::task::spawn_blocking(move || {
                // Earlier Windows versions reverse WTS session lock flags.
                ensure!(
                    base::platform::windows::is_windows_version_or_greater(6, 2, 0, 0, 0)
                        && interactive_process()
                        && unlocked_desktop(),
                    "Unlocked non-elevated interactive desktop required"
                );
                trusted_exe(&exe)
            })
            .await??;
            Ok(Self::new(source, Launch::Legacy(exe)))
        }

        pub(in crate::server::connection) fn policy_enabled() -> bool {
            Config::get_option(STREAMING_POLICY) == "Y"
        }

        pub(in crate::server::connection) async fn prepare_negotiated(
            index: usize,
            display: Option<&DisplayInfo>,
        ) -> ResultType<Self> {
            let d = display
                .filter(|d| primary(d))
                .context("No matching primary display")?;
            let source = Source {
                index,
                name: d.name.clone(),
                negotiated: true,
            };
            let process_ok = tokio::task::spawn_blocking(|| {
                base::platform::windows::is_windows_version_or_greater(6, 2, 0, 0, 0)
                    && negotiated_process()
                    && unlocked_desktop()
            })
            .await?;
            ensure!(
                process_ok && source.allowed(),
                "Capture requires an approved unlocked physical desktop"
            );
            let pipe = crate::streaming_control::open_capture(&source.name).await?;
            ensure!(source.allowed(), "Capture permission revoked");
            Ok(Self::new(source, Launch::Negotiated(pipe)))
        }

        fn new(source: Source, launch: Launch) -> Self {
            let (tx, frames) = mpsc::channel(2);
            Self {
                source,
                launch: Some((launch, tx)),
                frames,
                live: Arc::new(AtomicBool::new(true)),
                worker: None,
            }
        }

        pub(in crate::server::connection) fn subscribe(
            &mut self,
            s: &mut Server,
            conn: ConnInner,
            noperms: &[&str],
        ) {
            let Some((launch, tx)) = self.launch.take() else {
                return;
            };
            for (name, service) in &s.services {
                if !Server::is_video_service_name(name) && !noperms.contains(&name.as_str()) {
                    service.on_subscribe(conn.clone());
                }
            }
            s.connections.insert(conn.id(), conn);
            let source = self.source.clone();
            let live = self.live.clone();
            self.worker = Some(tokio::spawn(async move {
                let result = match launch {
                    Launch::Legacy(exe) => pump(exe, &source, &tx).await,
                    Launch::Negotiated(pipe) => pump_negotiated(pipe, &source, &tx).await,
                };
                if let Err(e) = result {
                    log::warn!("Private desktop capture stopped: {e}");
                }
                live.store(false, Ordering::Release);
            }));
        }

        pub(in crate::server::connection) fn negotiated_permission_revoked(&self) -> bool {
            self.source.negotiated && !self.source.allowed()
        }

        pub(in crate::server::connection) async fn next(&mut self) -> Option<Message> {
            let msg = self.frames.recv().await?;
            (self.live.load(Ordering::Acquire) && self.source.allowed()).then_some(msg)
        }

        pub(in crate::server::connection) fn revoke(&mut self) {
            self.live.store(false, Ordering::Release);
            self.launch.take();
            if let Some(task) = self.worker.take() {
                task.abort();
            }
            self.frames.close();
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            self.revoke();
        }
    }

    pub(super) fn capture_working_dir(exe: &std::path::Path) -> ResultType<&std::path::Path> {
        let parent = exe.parent().context("Missing executable directory")?;
        // Sunshine exits before emitting media with a verbatim current directory, though
        // CreateProcess accepts the same prefix on the executable itself.
        let cwd = parent
            .to_str()
            .and_then(|dir| dir.strip_prefix(r"\\?\"))
            .map(std::path::Path::new)
            .unwrap_or(parent);
        ensure!(
            std::fs::canonicalize(cwd)? == parent,
            "Capture working directory must resolve to the executable directory"
        );
        Ok(cwd)
    }

    async fn pump_negotiated(
        mut pipe: NamedPipeClient,
        source: &Source,
        tx: &mpsc::Sender<Message>,
    ) -> ResultType<()> {
        ensure!(source.allowed(), "Capture permission revoked");
        let display = i32::try_from(source.index)?;
        let forward = async {
            loop {
                let msg = read_frame(&mut pipe, display).await?;
                tx.send(msg).await.context("Capture subscription closed")?;
            }
        };
        // Do not cancel a partial frame on a policy tick. Stop the whole pipe on revocation.
        tokio::pin!(forward);
        let mut guard = time::interval(Duration::from_millis(100));
        loop {
            tokio::select! {
                biased;
                _ = guard.tick() => ensure!(source.allowed(), "Capture source or policy revoked"),
                _ = tx.closed() => return Ok(()),
                result = &mut forward => return result,
            }
        }
    }

    async fn pump(exe: PathBuf, source: &Source, tx: &mpsc::Sender<Message>) -> ResultType<()> {
        ensure!(
            source.allowed() && interactive_process(),
            "Capture permission revoked"
        );
        let cwd = capture_working_dir(&exe)?;
        let mut child = Command::new(&exe)
            .args(["--rustdesk-capture", "1280", "720", "30", "8000"])
            .current_dir(cwd)
            .env_remove(PEER)
            .env_remove(EXE)
            .env("RUSTDESK_CAPTURE_DISPLAY", &source.name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .kill_on_drop(true)
            .spawn()?;
        let mut output = child.stdout.take().context("Missing capture pipe")?;
        let display = i32::try_from(source.index)?;
        let forward = async {
            loop {
                let msg = match read_frame(&mut output, display).await {
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof) =>
                    {
                        // The pipe can close just before the process exit becomes observable.
                        if let Ok(Ok(status)) =
                            time::timeout(Duration::from_millis(50), child.wait()).await
                        {
                            if let Some(code) = status.code() {
                                log::warn!("Private desktop capture EOF: child exit code {code}");
                            }
                        }
                        return Err(error);
                    }
                    result => result?,
                };
                tx.send(msg).await.context("Capture subscription closed")?;
            }
        };
        // A silent encoder or full queue must not postpone revocation. Keep read_exact alive
        // across guard ticks: cancelling mid-header would lose framing.
        tokio::pin!(forward);
        let mut guard = time::interval(Duration::from_millis(100));
        loop {
            tokio::select! {
                result = &mut forward => return result,
                _ = guard.tick() => ensure!(source.allowed(), "Capture source revoked"),
                _ = tx.closed() => return Ok(()),
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{message, video_frame};
    use hbb_common::tokio;

    fn record(data: &[u8]) -> Vec<u8> {
        let mut out = b"RDM1\x01\x01\x00\x00".to_vec();
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&321u32.to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn capture_launch_uses_an_ordinary_drive_working_directory() {
        let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let cwd = super::desktop::capture_working_dir(&exe).unwrap();
        assert!(
            matches!(cwd.components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
        );
        assert_eq!(std::fs::canonicalize(cwd).unwrap(), exe.parent().unwrap());
    }

    #[tokio::test]
    async fn forwards_one_capture_au_with_its_display_and_timestamp() {
        let data = b"\0\0\0\x01\x67\x42\0\0\x01\x68\x55\0\0\x01\x65\x80";
        let bytes = record(data);
        let msg = read_frame(&mut bytes.as_slice(), 2).await.unwrap();
        let Some(message::Union::VideoFrame(vf)) = msg.union else {
            panic!("Expected video")
        };
        let Some(video_frame::Union::H264s(batch)) = vf.union else {
            panic!("Expected H264")
        };
        assert_eq!(vf.display, 2);
        assert_eq!(batch.frames.len(), 1);
        let au = &batch.frames[0];
        assert!(au.key);
        assert_eq!(au.pts, 321);
        assert_eq!(au.data.as_ref(), data);
    }

    #[tokio::test]
    async fn rejects_unframed_truncated_oversized_or_non_restart_keys() {
        let mut bad_header = record(&[1]);
        bad_header[7] = 2;
        let mut oversized = record(&[]);
        oversized[8..12].copy_from_slice(&(MAX_AU as u32 + 1).to_le_bytes());
        for bytes in [
            bad_header,
            oversized,
            record(&[]),
            vec![1; 7],
            record(b"\0\0\x01\x65\x80"),
        ] {
            assert!(read_frame(&mut bytes.as_slice(), 0).await.is_err());
        }
    }
}
