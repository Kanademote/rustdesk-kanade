use super::streaming_input;
use crate::{common, loopback_gamestream, ui_session_interface::ConnectionRoundState};
use base::message_proto::{
    streaming_ack::Status, video_frame, CaptureDisplays, PeerInfo, StreamingAck, VideoFrame,
};
use bytes::Bytes;
use hbb_common::{
    anyhow::{anyhow, bail, Context},
    log,
    tokio::{
        self,
        io::{AsyncWrite, AsyncWriteExt},
        process::Command,
        sync::{mpsc, oneshot, Notify},
        task::JoinHandle,
        time::{self, Duration},
    },
    ResultType,
};
use std::{
    collections::VecDeque,
    env,
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf, Prefix},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

const PEER_ENV: &str = "RUSTDESK_LOOPBACK_INGEST_PEER";
const EXE_ENV: &str = "RUSTDESK_LOOPBACK_INGEST_SUNSHINE";
const STATE_ENV: &str = "RUSTDESK_LOOPBACK_INGEST_STATE";
const PORT_ENV: &str = "RUSTDESK_LOOPBACK_INGEST_PORT";
const DISPLAY_ENV: &str = "RUSTDESK_LOOPBACK_INGEST_DISPLAY";
const SOURCE_MARKER: &str = "sunshine_h264_capture";
const MAX_ACCESS_UNIT: usize = 4 * 1024 * 1024;
const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
const MAX_PENDING_PACKETS: usize = 4;
const MAX_ACCESS_UNITS_PER_MESSAGE: usize = 16;
const CHILD_EOF_GRACE: Duration = Duration::from_millis(250);
const ROUND_CHECK_INTERVAL: Duration = Duration::from_millis(100);
const RECONNECT_LEASE_WAIT: Duration = Duration::from_millis(500);
static ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
pub(super) enum Ingest {
    #[default]
    Off,
    Pending(i32),
    Active {
        display: i32,
        sink: Sink,
    },
    Stopping(JoinHandle<()>),
}

impl Ingest {
    pub(super) fn for_transport(
        peer_id: &str,
        desktop: bool,
        secure: bool,
        pk: Option<&[u8]>,
    ) -> Self {
        let Ok(expected) = env::var(PEER_ENV) else {
            return Self::Off;
        };
        if !eligible_peer(&expected, peer_id, desktop, secure, pk) {
            return Self::Off;
        }
        match env::var_os(DISPLAY_ENV)
            .as_deref()
            .map(loopback_gamestream::decimal::<i32>)
        {
            Some(Some(display)) => Self::Pending(display),
            None => Self::Pending(0),
            Some(None) => {
                log::warn!("Loopback GameStream: invalid {DISPLAY_ENV}");
                Self::Off
            }
        }
    }

    pub(super) fn login_display(&self, info: &PeerInfo) -> Option<i32> {
        self.selected_display()
            .filter(|display| authorized_display(info, *display))
    }

    pub(super) fn start_after_login(
        &mut self,
        authorized: Option<i32>,
        round_state: &Arc<Mutex<ConnectionRoundState>>,
        round: u32,
    ) {
        let display = match self {
            Self::Pending(display) => *display,
            Self::Active { display, .. } if authorized != Some(*display) => {
                self.stop();
                return;
            }
            _ => return,
        };
        *self = Self::Off;
        if !current_round(round_state, round) || authorized != Some(display) {
            log::warn!(
                "Loopback GameStream: login did not authorize the requested Sunshine display"
            );
            return;
        }
        let round_state = round_state.clone();
        let sink = Sink::spawn(move |pending, cancelled| {
            run_child(pending, cancelled, round_state, round)
        });
        *self = Self::Active { display, sink };
    }

    pub(super) fn start_negotiated(
        &mut self,
        display: i32,
        round_state: &Arc<Mutex<ConnectionRoundState>>,
        round: u32,
        input: Option<mpsc::Sender<streaming_input::Event>>,
        notice: impl Fn(&str) + Send + Sync + 'static,
    ) -> bool {
        if matches!(self, Self::Off) && current_round(round_state, round) {
            let round_state = round_state.clone();
            let sink = Sink::spawn(move |pending, cancelled| async move {
                let result = run_negotiated(
                    pending,
                    cancelled,
                    round_state.clone(),
                    round,
                    input,
                    &notice,
                )
                .await;
                if result.is_err() && current_round(&round_state, round) {
                    notice("Moonlight streaming stopped or could not start. Check local Sunshine and the dedicated Moonlight profile. For ordinary RustDesk desktop capture, turn streaming off and reconnect.");
                }
                result
            });
            *self = Self::Active { display, sink };
            return true;
        }
        false
    }

    pub(super) fn is_active(&self) -> bool {
        matches!(self, Self::Active { .. })
    }

    pub(super) fn stop_if_switched(&mut self, display: i32) {
        if self
            .selected_display()
            .is_some_and(|selected| display != selected)
        {
            self.stop();
        }
    }

    pub(super) fn stop_if_capture_changed(&mut self, displays: &CaptureDisplays) {
        if self.selected_display().is_some_and(|d| {
            displays.add.iter().any(|display| *display != d)
                || displays.sub.contains(&d)
                || (!displays.set.is_empty() && displays.set.as_slice() != [d])
        }) {
            self.stop();
        }
    }

    pub(super) fn offer_video(&mut self, frame: &VideoFrame) {
        let Self::Active { display, sink } = self else {
            return;
        };
        if frame.display != *display {
            return;
        }
        let Some(video_frame::Union::H264s(batch)) = &frame.union else {
            log::warn!("Loopback GameStream: advertised Sunshine display stopped sending H.264");
            self.stop();
            return;
        };
        if batch.frames.len() > MAX_ACCESS_UNITS_PER_MESSAGE {
            log::warn!("Loopback GameStream: too many H.264 access units in one message");
            self.stop();
            return;
        }
        for frame in &batch.frames {
            if !sink.offer(&frame.data, frame.key, frame.pts) {
                self.stop();
                break;
            }
        }
    }

    pub(super) fn stop_if_active(&mut self) {
        if matches!(self, Self::Active { .. }) {
            self.stop();
        }
    }

    pub(super) fn stop(&mut self) {
        match std::mem::take(self) {
            Self::Active { sink, .. } => {
                *self = Self::Stopping(sink.cancel());
            }
            stopping @ Self::Stopping(_) => *self = stopping,
            _ => {}
        }
    }

    pub(super) async fn shutdown(&mut self) {
        self.stop();
        if let Self::Stopping(task) = std::mem::take(self) {
            if let Err(err) = task.await {
                log::warn!("Loopback GameStream child task failed: {err}");
            }
        }
    }

    fn selected_display(&self) -> Option<i32> {
        match self {
            Self::Off | Self::Stopping(_) => None,
            Self::Pending(display) | Self::Active { display, .. } => Some(*display),
        }
    }
}

fn current_round(state: &Mutex<ConnectionRoundState>, round: u32) -> bool {
    state.lock().is_ok_and(|state| !state.is_round_gt(round))
}

pub(super) fn eligible_peer(
    expected: &str,
    actual: &str,
    desktop: bool,
    secure: bool,
    pk: Option<&[u8]>,
) -> bool {
    desktop
        && secure
        && pk.is_some_and(|pk| pk.len() == 32)
        && expected == actual
        && common::is_valid_untrusted_peer_id(expected)
        && !expected.contains('@')
        && !common::is_direct_ip_access(expected)
}

fn valid_display(info: &PeerInfo, display: i32) -> bool {
    let Ok(index) = usize::try_from(display) else {
        return false;
    };
    display == info.current_display
        && info
            .displays
            .get(index)
            .is_some_and(|d| d.width > 0 && d.height > 0)
}

pub(super) fn negotiated_display(
    nonce: u64,
    ack: Option<&StreamingAck>,
    info: &PeerInfo,
) -> Result<i32, &'static str> {
    let Some(ack) = ack else {
        return Err("The remote RustDesk does not support Moonlight streaming. Connected to the RustDesk desktop only.");
    };
    if nonce == 0 || ack.nonce != nonce || ack.version != crate::client::STREAMING_VERSION {
        return Err("The remote streaming response did not match this login. Connected to the RustDesk desktop only.");
    }
    match ack.status.enum_value() {
        Ok(Status::ACCEPTED) if valid_display(info, ack.display) => Ok(ack.display),
        Ok(Status::DISABLED) => Err("The remote device has not allowed streaming capture. Connected to the RustDesk desktop only."),
        Ok(Status::UNAVAILABLE) => {
            use crate::streaming_control::SunshineServiceNotRegistered;
            let service_required = serde_json::from_str::<serde_json::Value>(&info.platform_additions)
                .ok()
                .and_then(|additions| additions.get(SunshineServiceNotRegistered::TAG)?.as_bool())
                == Some(true);
            if service_required {
                Err("The remote device needs the compatible Sunshine Windows service installed and running. Connected to the RustDesk desktop only.")
            } else {
                Err("Remote Sunshine capture is not available for this desktop. Connected to the RustDesk desktop only.")
            }
        }
        Ok(Status::UNSUPPORTED) => Err("The remote device does not support this streaming session. Connected to the RustDesk desktop only."),
        _ => Err("The remote device did not authorize a valid streaming display. Connected to the RustDesk desktop only."),
    }
}

fn authorized_display(info: &PeerInfo, display: i32) -> bool {
    valid_display(info, display)
        && serde_json::from_str::<serde_json::Value>(&info.platform_additions)
            .ok()
            .and_then(|additions| additions.get(SOURCE_MARKER)?.as_bool())
            == Some(true)
}

struct Lease;

impl Lease {
    fn try_acquire() -> Option<Self> {
        ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(Self)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
    }
}

fn required_path(name: &str) -> ResultType<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("Missing {name}"))
}

// Sunshine's state-directory parser requires an ordinary drive path, not the
// verbatim spelling returned by Windows canonicalize(). Never pass an unchecked alias.
fn sunshine_state_arg(canonical: &Path) -> ResultType<PathBuf> {
    let arg = match canonical.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(_) => {
                let wide: Vec<_> = canonical.as_os_str().encode_wide().skip(4).collect();
                PathBuf::from(OsString::from_wide(&wide))
            }
            Prefix::Disk(_) => canonical.to_path_buf(),
            _ => bail!("Expected a local drive path for Sunshine state"),
        },
        _ => bail!("Expected an absolute drive path for Sunshine state"),
    };
    if !arg.is_absolute() || loopback_gamestream::trusted_state_dir(&arg)? != canonical {
        bail!("Ordinary Sunshine state path does not resolve to the verified directory");
    }
    Ok(arg)
}

fn child_command() -> ResultType<Command> {
    let exe = loopback_gamestream::trusted_exe(&required_path(EXE_ENV)?)?;
    let state = loopback_gamestream::trusted_state_dir(&required_path(STATE_ENV)?)?;
    for file in [
        "loopback-key.pem",
        "loopback-cert.pem",
        "loopback-pairings.json",
    ] {
        if !std::fs::symlink_metadata(state.join(file)).is_ok_and(|m| m.file_type().is_file()) {
            bail!("Loopback GameStream: the existing state directory lacks a regular {file}");
        }
    }
    let port = match env::var_os(PORT_ENV) {
        Some(value) => loopback_gamestream::decimal(&value).context("Invalid ingest base port")?,
        None => loopback_gamestream::DEFAULT_PORT,
    };
    loopback_gamestream::validate_base_port(port)?;
    let working_dir = exe
        .parent()
        .context("Sunshine executable has no local directory")?
        .to_owned();
    let mut command = Command::new(exe);
    command
        .current_dir(working_dir)
        .arg("--loopback-gamestream-ingest")
        .arg(sunshine_state_arg(&state)?)
        .arg(port.to_string())
        .env_remove(PEER_ENV)
        .env_remove(EXE_ENV)
        .env_remove(STATE_ENV)
        .env_remove(PORT_ENV)
        .env_remove(DISPLAY_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    Ok(command)
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Packet>,
    bytes: usize,
    has_reference: bool,
    origin_pts: Option<i64>,
    last_pts: Option<i64>,
}

impl Queue {
    fn lose_reference(&mut self) {
        self.frames.clear();
        self.bytes = 0;
        self.has_reference = false;
    }

    fn offer(&mut self, data: &Bytes, key: bool, pts: i64) -> bool {
        let Some(restart) = access_unit(data, key) else {
            self.lose_reference();
            return true;
        };
        if pts < 0 || self.last_pts.is_some_and(|last| pts < last) {
            return false;
        }
        if self.frames.len() == MAX_PENDING_PACKETS || self.bytes + data.len() > MAX_PENDING_BYTES {
            self.lose_reference();
        }
        if !self.has_reference && !restart {
            return true;
        }
        let origin = *self.origin_pts.get_or_insert(pts);
        let Ok(timestamp) = u32::try_from(pts - origin) else {
            return false;
        };
        self.last_pts = Some(pts);
        self.has_reference = true;
        self.bytes += data.len();
        self.frames.push_back(Packet {
            data: data.clone(),
            key,
            timestamp,
        });
        true
    }

    fn pop(&mut self) -> Option<Packet> {
        let packet = self.frames.pop_front()?;
        self.bytes -= packet.data.len();
        Some(packet)
    }
}

// Match the receiver's Annex B checks, including parameter sets before the first IDR slice.
fn access_unit(data: &[u8], key: bool) -> Option<bool> {
    if data.len() > MAX_ACCESS_UNIT {
        return None;
    }
    fn next_nal(data: &[u8], from: usize) -> Option<usize> {
        data[from..]
            .windows(3)
            .position(|w| w == [0, 0, 1])
            .map(|i| from + i + 3)
    }
    let mut nal = next_nal(data, 0).filter(|i| *i <= 4);
    let (mut sps, mut pps, mut idr, mut restart) = (false, false, None, false);
    while let Some(i) = nal {
        let header = *data.get(i)?;
        let kind = header & 0x1f;
        let next = next_nal(data, i + 1);
        if i + 1 >= data.len()
            || header & 0x80 != 0
            || !(1..24).contains(&kind)
            || next.is_some_and(|next| next <= i + 4)
        {
            return None;
        }
        if idr.is_none() {
            sps |= kind == 7;
            pps |= kind == 8;
        }
        if matches!(kind, 1 | 5) {
            let this_is_idr = kind == 5;
            match idr {
                Some(previous) if previous != this_is_idr => return None,
                None => {
                    idr = Some(this_is_idr);
                    restart = this_is_idr && sps && pps;
                }
                _ => {}
            }
        }
        nal = next;
    }
    (idr == Some(key)).then_some(restart)
}

struct Packet {
    data: Bytes,
    key: bool,
    timestamp: u32,
}

impl Packet {
    fn header(&self) -> [u8; 16] {
        let mut header = [0; 16];
        header[..4].copy_from_slice(b"RDM1");
        header[4] = 1;
        header[5] = u8::from(self.key);
        header[8..12].copy_from_slice(&(self.data.len() as u32).to_le_bytes());
        header[12..16].copy_from_slice(&self.timestamp.to_le_bytes());
        header
    }

    async fn write(&self, pipe: &mut (impl AsyncWrite + Unpin)) -> std::io::Result<()> {
        pipe.write_all(&self.header()).await?;
        pipe.write_all(&self.data).await
    }
}

#[derive(Default)]
struct Pending {
    queue: Mutex<Queue>,
    wake: Notify,
}

impl Pending {
    async fn next(&self) -> Packet {
        loop {
            if let Some(packet) = self.queue.lock().unwrap().pop() {
                return packet;
            }
            self.wake.notified().await;
        }
    }
}

pub(super) struct Sink {
    pending: Arc<Pending>,
    finished: Arc<AtomicBool>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl Sink {
    fn spawn<F>(run: impl FnOnce(Arc<Pending>, oneshot::Receiver<()>) -> F) -> Self
    where
        F: std::future::Future<Output = ResultType<()>> + Send + 'static,
    {
        let pending = Arc::new(Pending::default());
        let finished = Arc::new(AtomicBool::new(false));
        let (stop, cancelled) = oneshot::channel();
        let task_pending = pending.clone();
        let task_finished = finished.clone();
        let run = run(task_pending, cancelled);
        let task = tokio::spawn(async move {
            let result = run.await;
            task_finished.store(true, Ordering::Release);
            if let Err(error) = result {
                log::warn!("Loopback GameStream stopped: {error:#}");
            }
        });
        Self {
            pending,
            finished,
            stop: Some(stop),
            task,
        }
    }

    fn cancel(mut self) -> JoinHandle<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.task
    }

    fn offer(&self, data: &Bytes, key: bool, pts: i64) -> bool {
        if self.finished.load(Ordering::Acquire) {
            return false;
        }
        if !self.pending.queue.lock().unwrap().offer(data, key, pts) {
            log::warn!(
                "Loopback GameStream: H.264 source timestamp reset or exceeded the RDM1 range"
            );
            return false;
        }
        self.pending.wake.notify_one();
        true
    }
}

async fn wait_for_stale_round(round_state: &Mutex<ConnectionRoundState>, round: u32) {
    while current_round(round_state, round) {
        time::sleep(ROUND_CHECK_INTERVAL).await;
    }
}

async fn run_negotiated(
    pending: Arc<Pending>,
    mut cancel: oneshot::Receiver<()>,
    round_state: Arc<Mutex<ConnectionRoundState>>,
    round: u32,
    input: Option<mpsc::Sender<streaming_input::Event>>,
    notice: &(impl Fn(&str) + Send + Sync),
) -> ResultType<()> {
    let Some(_lease) = (tokio::select! {
        biased;
        _ = &mut cancel => None,
        _ = wait_for_stale_round(&round_state, round) => None,
        lease = time::timeout(RECONNECT_LEASE_WAIT, async {
            loop {
                if let Some(lease) = Lease::try_acquire() {
                    break lease;
                }
                time::sleep(Duration::from_millis(25)).await;
            }
        }) => Some(lease.context("A local Sunshine ingest consumer is already active")?),
    }) else {
        return Ok(());
    };
    let (pipe, pid, port, interactive) = tokio::select! {
        biased;
        _ = &mut cancel => return Ok(()),
        _ = wait_for_stale_round(&round_state, round) => return Ok(()),
        endpoint = async {
            if input.as_ref().is_some_and(|sender| !sender.is_closed()) {
                crate::streaming_control::open_ingest_input().await
            } else {
                let (pipe, pid, port) = crate::streaming_control::open_ingest().await?;
                Ok((pipe, pid, port, false))
            }
        } => endpoint?,
    };
    if !matches!(cancel.try_recv(), Err(oneshot::error::TryRecvError::Empty))
        || !current_round(&round_state, round)
    {
        return Ok(());
    }
    // Do not abandon a potentially in-flight CreateProcess. Take ownership, then reap on
    // cancellation; the same process lease prevents a second launch during reconnect.
    let mut player = crate::streaming_control::launch_player(pid, port).await?;
    if !interactive
        && input.as_ref().is_some_and(|sender| !sender.is_closed())
        && current_round(&round_state, round)
    {
        notice(
            "Local Sunshine does not support Moonlight keyboard and mouse. Streaming is view-only.",
        );
    }
    let (reader, mut writer) = tokio::io::split(pipe);
    let input = input.filter(|_| interactive);
    let result: std::io::Result<()> = tokio::select! {
        biased;
        _ = &mut cancel => Ok(()),
        _ = wait_for_stale_round(&round_state, round) => Ok(()),
        status = player.wait() => {
            let status = status.context("Cannot wait for Moonlight")?;
            if !status.success() { bail!("Moonlight exited ({status})"); }
            return Ok(());
        }
        received = async move {
            match input {
                Some(sender) => streaming_input::read_events(reader, sender).await,
                None => std::future::pending().await,
            }
        } => received,
        written = async {
            loop {
                let packet = pending.next().await;
                if !current_round(&round_state, round) {
                    return Ok(());
                }
                packet.write(&mut writer).await?;
            }
        } => written,
    };
    drop(writer);
    let stopped = player.kill().await.context("Cannot stop Moonlight");
    result.context("Local Sunshine ingest pipe stopped")?;
    stopped
}

async fn run_child(
    pending: Arc<Pending>,
    mut cancel: oneshot::Receiver<()>,
    round_state: Arc<Mutex<ConnectionRoundState>>,
    round: u32,
) -> ResultType<()> {
    // A reconnect can log in before the previous round finishes reaping its child.
    let Some(_lease) = (tokio::select! {
        biased;
        _ = &mut cancel => None,
        _ = wait_for_stale_round(&round_state, round) => None,
        lease = time::timeout(RECONNECT_LEASE_WAIT, async {
            loop {
                if let Some(lease) = Lease::try_acquire() {
                    break lease;
                }
                time::sleep(Duration::from_millis(25)).await;
            }
        }) => Some(lease.context("A Sunshine ingest child is already active")?),
    }) else {
        return Ok(());
    };
    let command = tokio::select! {
        biased;
        _ = &mut cancel => return Ok(()),
        _ = wait_for_stale_round(&round_state, round) => return Ok(()),
        result = tokio::task::spawn_blocking(child_command) => result??,
    };
    if !current_round(&round_state, round) {
        return Ok(());
    }
    let runtime = tokio::runtime::Handle::current();
    let spawn_round = round_state.clone();
    // Once CreateProcess starts, retain the lease until we own and can reap its result.
    let child = tokio::task::spawn_blocking(move || {
        let _enter = runtime.enter();
        let mut command = command;
        if current_round(&spawn_round, round) {
            command.spawn().map(Some)
        } else {
            Ok(None)
        }
    })
    .await?
    .context("Cannot start local Sunshine ingest")?;
    let Some(mut child) = child else {
        return Ok(());
    };
    let Some(mut pipe) = child.stdin.take() else {
        child.kill().await.context("Cannot stop Sunshine ingest")?;
        bail!("Sunshine ingest stdin was not available");
    };
    if let Some(pid) = child.id() {
        log::info!("Loopback GameStream Sunshine ingest PID: {pid}");
    }
    let pipe_result: std::io::Result<()> = tokio::select! {
        biased;
        _ = &mut cancel => Ok(()),
        _ = wait_for_stale_round(&round_state, round) => Ok(()),
        status = child.wait() => {
            let status = status.context("Cannot wait for Sunshine ingest")?;
            bail!("Sunshine ingest exited ({status})");
        }
        written = async {
            loop {
                let packet = pending.next().await;
                if !current_round(&round_state, round) {
                    return Ok(());
                }
                packet.write(&mut pipe).await?;
            }
        } => written,
    };
    drop(pipe);
    match time::timeout(CHILD_EOF_GRACE, child.wait()).await {
        Ok(status) => {
            status.context("Cannot wait for Sunshine ingest after EOF")?;
        }
        Err(_) => child.kill().await.context("Cannot stop Sunshine ingest")?,
    }
    pipe_result.context("Cannot write Sunshine ingest stdin")
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::DisplayInfo;
    use hbb_common::tokio::io::AsyncReadExt;

    const KEY: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x42, 0x11, 0, 0, 1, 0x68, 0x11, 0x22, 0, 0, 1, 0x65, 0x11, 0x22,
    ];
    const DELTA: &[u8] = &[0, 0, 1, 0x41, 0x11, 0x22];
    const IDR_ONLY: &[u8] = &[0, 0, 1, 0x65, 0x11, 0x22];

    #[test]
    fn sunshine_receives_the_verified_state_directory_without_a_verbatim_prefix() {
        let canonical = loopback_gamestream::trusted_state_dir(&env::temp_dir()).unwrap();
        let arg = sunshine_state_arg(&canonical).unwrap();
        assert!(
            matches!(arg.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        );
        assert_eq!(std::fs::canonicalize(arg).unwrap(), canonical);
    }

    #[test]
    fn requires_intended_authenticated_desktop_and_exact_boolean_marker() {
        let key = [1; 32];
        assert!(eligible_peer("1234567", "1234567", true, true, Some(&key)));
        assert!(!eligible_peer("1234567", "abc", true, true, Some(&key)));
        assert!(!eligible_peer(
            "1234567",
            "1234567",
            false,
            true,
            Some(&key)
        ));
        assert!(!eligible_peer(
            "1234567",
            "1234567",
            true,
            false,
            Some(&key)
        ));
        assert!(!eligible_peer("1234567", "1234567", true, true, None));
        assert!(!eligible_peer(
            "127.0.0.1",
            "127.0.0.1",
            true,
            true,
            Some(&key)
        ));
        assert!(!eligible_peer(
            "1@remote",
            "1@remote",
            true,
            true,
            Some(&key)
        ));
        let mut info = PeerInfo {
            current_display: 1,
            displays: vec![
                DisplayInfo::new(),
                DisplayInfo {
                    width: 1920,
                    height: 1080,
                    ..Default::default()
                },
            ],
            platform_additions: r#"{"sunshine_h264_capture":true}"#.into(),
            ..Default::default()
        };
        assert!(authorized_display(&info, 1));
        assert!(!authorized_display(&info, 0));
        assert!(!authorized_display(&info, -1));
        for malformed in [
            "",
            "{}",
            r#"{"sunshine_h264_capture":false}"#,
            r#"{"sunshine_h264_capture":"true"}"#,
        ] {
            info.platform_additions = malformed.into();
            assert!(!authorized_display(&info, 1));
        }
    }

    #[test]
    fn negotiated_display_requires_acceptance_for_the_same_round() {
        let nonce = 42;
        let mut ack = StreamingAck {
            version: crate::client::STREAMING_VERSION,
            status: Status::ACCEPTED.into(),
            display: 0,
            nonce,
            ..Default::default()
        };
        let info = PeerInfo {
            displays: vec![DisplayInfo {
                width: 1920,
                height: 1080,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(negotiated_display(nonce, Some(&ack), &info), Ok(0));
        assert!(negotiated_display(nonce, None, &info).is_err());
        assert!(negotiated_display(nonce + 1, Some(&ack), &info).is_err());
        assert!(negotiated_display(0, Some(&ack), &info).is_err());
        ack.version += 1;
        assert!(negotiated_display(nonce, Some(&ack), &info).is_err());
        ack.version = crate::client::STREAMING_VERSION;
        ack.display = 1;
        assert!(negotiated_display(nonce, Some(&ack), &info).is_err());
        ack.display = 0;
        ack.status = Status::DISABLED.into();
        assert!(negotiated_display(nonce, Some(&ack), &info).is_err());
    }

    #[test]
    fn missing_sunshine_service_notice_requires_a_matching_unavailable_ack() {
        const SERVICE_REQUIRED: &str = "The remote device needs the compatible Sunshine Windows service installed and running. Connected to the RustDesk desktop only.";
        const GENERIC_UNAVAILABLE: &str = "Remote Sunshine capture is not available for this desktop. Connected to the RustDesk desktop only.";
        let nonce = 42;
        let mut ack = StreamingAck {
            version: crate::client::STREAMING_VERSION,
            status: Status::UNAVAILABLE.into(),
            nonce,
            ..Default::default()
        };
        let mut info = PeerInfo::new();
        for additions in [
            "",
            "{",
            r#"{"streaming_sunshine_service_required":"true"}"#,
            r#"{"streaming_sunshine_service_required":false}"#,
        ] {
            info.platform_additions = additions.into();
            assert_eq!(
                negotiated_display(nonce, Some(&ack), &info),
                Err(GENERIC_UNAVAILABLE)
            );
        }
        info.platform_additions = r#"{"streaming_sunshine_service_required":true}"#.into();
        assert_eq!(
            negotiated_display(nonce, Some(&ack), &info),
            Err(SERVICE_REQUIRED)
        );
        assert_ne!(
            negotiated_display(nonce + 1, Some(&ack), &info),
            Err(SERVICE_REQUIRED)
        );
        assert_ne!(
            negotiated_display(nonce, None, &info),
            Err(SERVICE_REQUIRED)
        );
        ack.version += 1;
        assert_ne!(
            negotiated_display(nonce, Some(&ack), &info),
            Err(SERVICE_REQUIRED)
        );
        ack.version = crate::client::STREAMING_VERSION;
        ack.status = Status::DISABLED.into();
        assert_ne!(
            negotiated_display(nonce, Some(&ack), &info),
            Err(SERVICE_REQUIRED)
        );
    }

    #[test]
    fn rejects_invalid_annex_b_and_requires_parameter_sets_at_restart() {
        assert_eq!(access_unit(KEY, true), Some(true));
        assert_eq!(access_unit(DELTA, false), Some(false));
        assert_eq!(access_unit(IDR_ONLY, true), Some(false));
        assert_eq!(access_unit(KEY, false), None);
        assert_eq!(access_unit(&[0, 0, 1, 0xe5], true), None);
        assert_eq!(access_unit(&[0, 0, 1], true), None);
        assert_eq!(access_unit(&[0, 1, 0x65], true), None);
        assert_eq!(access_unit(&[0, 0, 0, 0, 1, 0x65], true), None);
    }

    #[test]
    fn overflow_and_bad_access_unit_discard_stale_deltas_until_next_independent_key() {
        let mut q = Queue::default();
        let key = Bytes::from_static(KEY);
        let delta = Bytes::from_static(DELTA);
        let idr_only = Bytes::from_static(IDR_ONLY);
        assert!(q.offer(&delta, false, 500));
        assert!(q.offer(&idr_only, true, 501));
        assert!(q.pop().is_none());
        assert!(q.offer(&key, true, 600));
        for i in 1..=MAX_PENDING_PACKETS {
            assert!(q.offer(&delta, false, 600 + i as i64));
        }
        assert!(q.pop().is_none());
        assert_eq!(q.bytes, 0);
        assert!(q.offer(&key, true, 650));
        assert_eq!(q.pop().unwrap().timestamp, 50);
        assert!(q.offer(&delta, false, 660));
        assert!(q.offer(&Bytes::new(), false, 670));
        assert!(q.pop().is_none());
        assert!(q.offer(&idr_only, true, 680));
        assert!(q.pop().is_none());
        assert!(!q.offer(&key, true, 650));
    }

    #[test]
    fn byte_budget_is_independent_of_packet_count() {
        let mut q = Queue::default();
        let key = Bytes::from_static(KEY);
        let mut large_delta = vec![0x55; MAX_ACCESS_UNIT];
        large_delta[..DELTA.len()].copy_from_slice(DELTA);
        let large_delta = Bytes::from(large_delta);
        assert!(q.offer(&key, true, 0));
        assert!(q.offer(&large_delta, false, 1));
        assert!(q.offer(&large_delta, false, 2));
        assert!(q.pop().is_none());
        assert!(q.offer(&key, true, 3));
        assert_eq!(q.pop().unwrap().timestamp, 3);
    }

    #[tokio::test]
    async fn writes_exact_rdm1_header_then_unchanged_payload() {
        let (mut sender, mut receiver) = tokio::io::duplex(1024);
        let packet = Packet {
            data: Bytes::from_static(KEY),
            key: true,
            timestamp: 0x0102_0304,
        };
        packet.write(&mut sender).await.unwrap();
        drop(sender);
        let mut wire = Vec::new();
        receiver.read_to_end(&mut wire).await.unwrap();
        assert_eq!(
            &wire[..16],
            &[
                b'R',
                b'D',
                b'M',
                b'1',
                1,
                1,
                0,
                0,
                KEY.len() as u8,
                0,
                0,
                0,
                4,
                3,
                2,
                1
            ]
        );
        assert_eq!(&wire[16..], KEY);
    }

    #[tokio::test]
    async fn superseded_round_releases_writer_even_without_more_frames() {
        let mut rounds = ConnectionRoundState::default();
        let old = rounds.new_round();
        let rounds = Arc::new(Mutex::new(rounds));
        let writer = tokio::spawn({
            let rounds = rounds.clone();
            async move { wait_for_stale_round(&rounds, old).await }
        });
        rounds.lock().unwrap().new_round();
        time::timeout(Duration::from_secs(2), writer)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn a_capture_change_disarms_a_pending_session_without_spawning_a_child() {
        let mut ingest = Ingest::Pending(1);
        ingest.stop_if_switched(1);
        ingest.stop_if_capture_changed(&CaptureDisplays {
            set: vec![1],
            ..Default::default()
        });
        assert_eq!(ingest.selected_display(), Some(1));
        ingest.stop_if_switched(0);
        assert_eq!(ingest.selected_display(), None);
        let mut ingest = Ingest::Pending(1);
        ingest.stop_if_capture_changed(&CaptureDisplays {
            sub: vec![1],
            ..Default::default()
        });
        assert_eq!(ingest.selected_display(), None);
    }
}
