//! Local permission for one Linux output. The live path pins the agent's
//! existing session before opening the question. Never reconnect on approval.
use plugged_in_platform::seat_lease::verify_unix_peer_credentials;
use plugged_in_protocol::{CarrierTier, SeatDescriptor};
use plugged_in_seat_client::{SeatClient, UnixSeatClient};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
#[cfg(test)]
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const ZENITY: &str = "/usr/bin/zenity";
const POLL: Duration = Duration::from_millis(20);
const CHANGED: &str = "The screen session changed or ended. Start Share sound again.";
const LIVE_UNAVAILABLE: &str = "The host cannot start sound on this share. Check the Linux agent is up to date. If sound was stopped, start a new screen share.";

#[expect(
    clippy::disallowed_methods,
    reason = "home(linux-sound): bounded /usr/bin/timeout invocation of pactl with status check"
)]
fn output_name() -> io::Result<String> {
    let output = Command::new("/usr/bin/timeout")
        .args(["--kill-after=1", "2", "/usr/bin/pactl", "get-default-sink"])
        .output()?;
    let sink = String::from_utf8_lossy(&output.stdout);
    let name = sink.trim_end_matches(['\r', '\n']);
    if !output.status.success()
        || name.is_empty()
        || name.len() > 255
        || name.starts_with('-')
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
    {
        return Err(io::Error::other("No supported speaker output found."));
    }
    Ok(name.to_owned())
}

fn seat() -> io::Result<SeatDescriptor> {
    UnixSeatClient::default_user()
        .ok_or_else(|| io::Error::other("No local seat."))?
        .with_timeout(Duration::from_secs(3))
        .status()
        .map_err(|_| {
            io::Error::other(
                "Could not check the local seat. Check that the Linux agent is running.",
            )
        })
}

pub(crate) fn require_idle_seat() -> io::Result<()> {
    let status = seat()?;
    if status.active_session.is_some() || status.active_screen_session.is_some() {
        return Err(io::Error::other("A local session is active."));
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Target {
    pid: u32,
    generation: u64,
    session: Option<String>,
}

impl Target {
    fn from_status(status: SeatDescriptor) -> io::Result<Self> {
        let session = if let Some(active) = status.active_screen_session {
            if active.role != "host" || active.source_mode != "display" {
                return Err(io::Error::other(
                    "Share sound on the computer hosting the physical display. Sidecar does not support sound.",
                ));
            }
            if !active.connected {
                return Err(io::Error::other(
                    "Wait for the screen to connect, then choose Share sound again.",
                ));
            }
            if active.is_relayed_low_bandwidth
                || !matches!(
                    active.carrier_tier,
                    CarrierTier::DirectLan | CarrierTier::TailscaleDirect
                )
            {
                return Err(io::Error::other(
                    "Sound requires a direct LAN or direct Tailscale screen connection.",
                ));
            }
            let id = active.session_id;
            if id.is_empty()
                || id.len() > 256
                || id.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(io::Error::other(CHANGED));
            }
            Some(id)
        } else if status.active_session.is_some() {
            return Err(io::Error::other(
                "Connect a physical display screen share before enabling sound.",
            ));
        } else {
            None
        };
        Ok(Self {
            pid: status.owner_pid,
            generation: status.owner_generation,
            session,
        })
    }

    fn verify(&self, status: SeatDescriptor, sink: &str, current: &str) -> io::Result<()> {
        if Self::from_status(status)? != *self {
            return Err(io::Error::other(CHANGED));
        }
        if current != sink {
            return Err(io::Error::other(
                "The speaker output changed. Review it and choose Share sound again.",
            ));
        }
        Ok(())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(linux-sound): bounded nonblocking socket greeting poll under absolute deadline"
    )]
    fn connect(&self, runtime: &Path) -> io::Result<Option<UnixStream>> {
        let Some(id) = &self.session else {
            return Ok(None);
        };
        let path = runtime.join("plugged-in-live-sound.sock");
        let meta = fs::symlink_metadata(&path).map_err(|_| io::Error::other(LIVE_UNAVAILABLE))?;
        if !meta.file_type().is_socket()
            || meta.uid() != fs::metadata("/proc/self")?.uid()
            || meta.mode() & 0o077 != 0
        {
            return Err(io::Error::other("The local sound socket is not private."));
        }
        let mut agent =
            UnixStream::connect(path).map_err(|_| io::Error::other(LIVE_UNAVAILABLE))?;
        let (_, pid) = verify_unix_peer_credentials(agent.as_raw_fd())
            .map_err(|_| io::Error::other("Could not verify the Linux agent."))?;
        if pid != Some(self.pid) {
            return Err(io::Error::other(CHANGED));
        }
        // Read exactly the bounded expected greeting under one absolute
        // deadline, so neither an endless line nor a slow trickle can stall us.
        agent.set_nonblocking(true)?;
        let expected = format!("LIVE1 {id}\n");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut remaining = expected.as_bytes();
        let mut buf = [0; 263];
        while !remaining.is_empty() {
            if Instant::now() >= deadline {
                return Err(io::Error::other(LIVE_UNAVAILABLE));
            }
            match agent.read(&mut buf[..remaining.len()]) {
                Ok(0) => return Err(io::Error::other(LIVE_UNAVAILABLE)),
                Ok(n) => {
                    remaining = remaining
                        .strip_prefix(&buf[..n])
                        .ok_or_else(|| io::Error::other(CHANGED))?
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                Err(e) => return Err(e),
            }
        }
        Ok(Some(agent))
    }
}

// The local trust boundary is the login UID. Only the owner may traverse
// the runtime directory or connect to its private, single-use socket.
fn socket_path(runtime: &Path) -> io::Result<PathBuf> {
    let dir = fs::symlink_metadata(runtime)?;
    if !runtime.is_absolute()
        || !dir.is_dir()
        || dir.uid() != fs::metadata("/proc/self")?.uid()
        || dir.mode() & 0o777 != 0o700
    {
        return Err(io::Error::other(
            "A private user runtime directory is required.",
        ));
    }
    Ok(runtime.join("plugged-in-sound.sock"))
}

// Serialise both launchers through question, waiting and playback. The
// kernel releases this lock even when the process dies without running Drop.
fn lock_window(runtime: &Path) -> io::Result<fs::File> {
    let path = runtime.join("plugged-in-sound.lock");
    let lock = match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(&path)?;
            if !meta.is_file() || meta.uid() != fs::metadata("/proc/self")?.uid() {
                return Err(io::Error::other("Invalid local sound lock."));
            }
            fs::File::open(path)?
        }
        Err(e) => return Err(e),
    };
    lock.try_lock().map_err(|e| match e {
        fs::TryLockError::WouldBlock => io::Error::from(io::ErrorKind::AddrInUse),
        fs::TryLockError::Error(e) => e,
    })?;
    Ok(lock)
}

struct SocketPath(PathBuf, u64);
impl Drop for SocketPath {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.0)
            && meta.file_type().is_socket()
            && meta.ino() == self.1
        {
            let _ = fs::remove_file(&self.0);
        }
    }
}

fn bind_idle(path: &Path) -> io::Result<(UnixListener, SocketPath)> {
    // A datagram probe refuses an orphan (ECONNREFUSED), but cannot
    // consume a live stream listener's only connection (EPROTOTYPE).
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_socket()
        && meta.uid() == fs::metadata("/proc/self")?.uid()
        && UnixDatagram::unbound()?
            .connect(path)
            .is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
    {
        drop(SocketPath(path.to_owned(), meta.ino()));
    }
    let listener = UnixListener::bind(path)?;
    let expected = fs::symlink_metadata(path)?;
    let socket = SocketPath(path.to_owned(), expected.ino());
    plugged_in_platform::linux::restrict_socket(path, &expected)?;
    listener.set_nonblocking(true)?;
    Ok((listener, socket))
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(linux-sound): zenity dialog command with kill_on_parent_exit and Dialog drop cleanup"
)]
fn dialog_command() -> Command {
    let mut command = Command::new(ZENITY);
    plugged_in_platform::linux::kill_on_parent_exit(&mut command);
    command
}

struct Dialog(Child);
impl Drop for Dialog {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(linux-sound): bounded nonblocking accept/read poll checked against dialog and deadline"
)]
fn authorise(
    path: &Path,
    live: Option<UnixStream>,
    sink: &str,
    deadline: Instant,
    mut visible: impl FnMut(bool) -> io::Result<bool>,
) -> io::Result<()> {
    let _socket;
    let active = live.is_some();
    let mut agent = if let Some(agent) = live {
        agent
    } else {
        let (listener, socket) = bind_idle(path)?;
        _socket = socket;
        loop {
            if Instant::now() >= deadline || !visible(false)? {
                return Ok(());
            }
            match listener.accept() {
                Ok((peer, _)) => break peer,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
                Err(e) => return Err(e),
            }
        }
    };
    if Instant::now() >= deadline || !visible(false)? {
        return Ok(());
    }
    agent.set_nonblocking(true)?;
    writeln!(agent, "SOUND1 {sink}")?;
    let mut sharing = false;
    while (sharing || Instant::now() < deadline) && visible(sharing)? {
        let mut ack = [0];
        match agent.read(&mut ack) {
            Ok(0) if active && !sharing => return Err(io::Error::other(CHANGED)),
            Ok(0) => return Ok(()),
            Ok(1) if ack[0] == b'1' && !sharing => sharing = true,
            Ok(1) if ack[0] == b'E' => {
                return Err(io::Error::other(
                    "The Linux audio output failed. Check the selected speaker and PipeWire.",
                ));
            }
            Ok(1) if ack[0] == b'T' => {
                return Err(io::Error::other(
                    "The viewer did not request sound in time. Start a new screen share and try again.",
                ));
            }
            Ok(_) => return Err(io::Error::other("Unexpected sound permission response.")),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(e) => return Err(e),
        }
    }
    // Dropping the accepted connection revokes the grant, including when
    // the dialog was dismissed, the deadline elapsed or an I/O call failed.
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(linux-sound): bounded zenity try_wait poll under 80s deadline"
)]
fn ask(sink: &str, mut live: Option<&mut UnixStream>) -> io::Result<bool> {
    let target = if live.is_some() {
        "the viewer of this screen session"
    } else {
        "the next approved screen session"
    };
    let mut question = Dialog(dialog_command()
        .args(["--question", "--title=Plugged In", "--width=450", "--default-cancel",
               "--no-markup", "--ok-label=Allow once", "--cancel-label=Cancel", "--text"])
        .arg(format!(
            "Share computer sound with {target}?\n\n\
             This includes all apps and notifications playing through {sink}. The microphone stays off.\n\n\
             Click Play sound on the Mac within 90 seconds of approval. You can stop sound here at any time."
        )).spawn()?);
    let deadline = Instant::now() + Duration::from_secs(80);
    loop {
        if let Some(agent) = live.as_deref_mut() {
            match agent.read(&mut [0]) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                _ => return Err(io::Error::other(CHANGED)),
            }
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        if let Some(result) = question.0.try_wait()? {
            return Ok(result.success());
        }
        thread::sleep(POLL);
    }
}

fn prompt() -> io::Result<()> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| io::Error::other("No graphical login session."))?;
    let runtime = Path::new(&runtime);
    let path = socket_path(runtime)?;
    let _lock = lock_window(runtime)?;
    let target = Target::from_status(seat()?)?;
    let sink = output_name()?;
    let mut live = target.connect(runtime)?;
    if !ask(&sink, live.as_mut())? {
        return Ok(());
    }
    target.verify(seat()?, &sink, &output_name()?)?;
    let waiting = if live.is_some() {
        "--text=Waiting for the viewer. Click Play sound on the Mac within 90 seconds."
    } else {
        "--text=Waiting for the next screen session. Connect on the Mac and click Play sound within 90 seconds."
    };
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut dialog = Dialog(
        dialog_command()
            .args([
                "--progress",
                "--title=Plugged In · Computer sound",
                "--width=430",
                "--pulsate",
                "--auto-close",
                "--cancel-label=Stop sound",
                waiting,
            ])
            .stdin(Stdio::piped())
            .spawn()?,
    );
    let mut updated = false;
    authorise(&path, live, &sink, deadline, |sharing| {
        if dialog.0.try_wait()?.is_some() {
            return Ok(false);
        }
        if sharing && !updated {
            let stdin = dialog
                .0
                .stdin
                .as_mut()
                .ok_or_else(|| io::Error::other("Stop button unavailable."))?;
            writeln!(
                stdin,
                "# Sharing computer sound from {sink}, including notifications. The microphone stays off."
            )?;
            updated = true;
        }
        Ok(true)
    })
}

pub(crate) fn run() -> Result<(), String> {
    prompt().map_err(|error| {
        let message = if error.kind() == io::ErrorKind::AddrInUse {
            "Computer sound is already in use. Close the other sound window first.".to_owned()
        } else {
            format!("Could not share computer sound. {error}")
        };
        let _ = dialog_command()
            .args([
                "--error",
                "--title=Plugged In",
                "--no-markup",
                "--text",
                &message,
            ])
            .status();
        message
    })
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "home(tests): unit test spawns mock live-sound peer thread"
)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixStream;

    #[test]
    fn private_single_use_grant_closes_on_stop_and_timeout() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("pi-test-sound-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let path = socket_path(&dir)?;
        let mut peer = None;
        let mut acknowledged = false;
        let mut playing = false;
        authorise(
            &path,
            None,
            "test",
            Instant::now() + Duration::from_secs(2),
            |active| {
                if peer.is_none() {
                    let client = UnixStream::connect(&path)?;
                    client.set_nonblocking(true)?;
                    peer = Some(client);
                } else if let Some(client) = &mut peer {
                    if active {
                        playing = true;
                        assert!(UnixStream::connect(&path).is_err());
                        return Ok(false);
                    }
                    let mut bytes = [0; 32];
                    match client.read(&mut bytes) {
                        Ok(n) => {
                            assert_eq!(&bytes[..n], b"SOUND1 test\n");
                            client.write_all(b"1")?;
                            acknowledged = true;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                        Err(e) => return Err(e),
                    }
                }
                Ok(true)
            },
        )?;
        assert!(acknowledged && playing && !path.exists());
        let mut client = peer.expect("one private connection");
        assert_eq!(client.read(&mut [0])?, 0);
        authorise(&path, None, "test", Instant::now(), |_| {
            panic!("already expired")
        })?;
        assert!(!path.exists());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750))?;
        assert!(socket_path(&dir).is_err());
        fs::remove_dir(dir)
    }

    fn status() -> SeatDescriptor {
        SeatDescriptor {
            owner_pid: std::process::id(),
            owner_generation: 7,
            active_screen_session: Some(plugged_in_protocol::ActiveScreenSession {
                session_id: "live-1".into(),
                role: "host".into(),
                source_mode: "display".into(),
                connected: true,
                carrier_tier: CarrierTier::DirectLan,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn permission_requires_same_direct_display_owner_session_and_output() -> io::Result<()> {
        let target = Target::from_status(status())?;
        target.verify(status(), "test", "test")?;
        assert!(target.verify(status(), "test", "new").is_err());
        let changes: [fn(&mut plugged_in_protocol::ActiveScreenSession); 7] = [
            |s| s.session_id = "live-2".into(),
            |s| s.role = "viewer".into(),
            |s| s.source_mode = "virtual".into(),
            |s| s.connected = false,
            |s| s.is_relayed_low_bandwidth = true,
            |s| s.carrier_tier = CarrierTier::TailscaleRelay,
            |s| s.session_id = "bad\nid".into(),
        ];
        for change in changes {
            let mut changed = status();
            change(changed.active_screen_session.as_mut().expect("live"));
            assert!(target.verify(changed, "test", "test").is_err());
        }
        let mut restarted = status();
        restarted.owner_generation += 1;
        assert!(target.verify(restarted, "test", "test").is_err());
        let mut ended = status();
        ended.active_screen_session = None;
        assert!(target.verify(ended, "test", "test").is_err());
        Ok(())
    }

    #[test]
    fn live_grant_stays_on_original_connection_after_socket_replacement() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("plugged-in-live-sound.sock");
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let worker = thread::spawn(move || -> io::Result<()> {
            let (mut peer, _) = listener.accept()?;
            peer.set_read_timeout(Some(Duration::from_secs(3)))?;
            peer.write_all(b"LIVE1 live-1\n")?;
            let mut grant = [0; 12];
            peer.read_exact(&mut grant)?;
            assert_eq!(&grant, b"SOUND1 test\n");
            peer.write_all(b"1")?;
            assert_eq!(peer.read(&mut [0])?, 0);
            Ok(())
        });
        let live = Target::from_status(status())?.connect(dir.path())?;
        fs::remove_file(&path)?;
        let replacement = UnixListener::bind(&path)?;
        replacement.set_nonblocking(true)?;
        let idle = dir.path().join("idle.sock");
        authorise(
            &idle,
            live,
            "test",
            Instant::now() + Duration::from_secs(2),
            |sharing| Ok(!sharing),
        )?;
        worker.join().expect("agent")?;
        assert!(matches!(replacement.accept(), Err(e) if e.kind()==io::ErrorKind::WouldBlock));
        assert!(!idle.exists());
        Ok(())
    }

    #[test]
    fn live_cancel_expiry_and_failure_never_offer_an_idle_grant() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let idle = dir.path().join("idle.sock");
        assert!(Target::from_status(status())?.connect(dir.path()).is_err());
        for remaining in [Duration::ZERO, Duration::from_secs(1)] {
            let (agent, mut peer) = UnixStream::pair()?;
            authorise(
                &idle,
                Some(agent),
                "test",
                Instant::now() + remaining,
                |_| Ok(false),
            )?;
            assert_eq!(peer.read(&mut [0])?, 0);
        }
        for ack in *b"ET?" {
            let (agent, mut peer) = UnixStream::pair()?;
            let mut replied = false;
            let result = authorise(
                &idle,
                Some(agent),
                "test",
                Instant::now() + Duration::from_secs(1),
                |started| {
                    assert!(!started);
                    if replied {
                        peer.write_all(&[ack])?;
                    }
                    replied = true;
                    Ok(true)
                },
            );
            assert!(result.is_err());
        }
        assert!(!idle.exists());
        Ok(())
    }

    #[test]
    fn stale_socket_recovery_preserves_live_and_replacement_listeners() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let lock = lock_window(dir.path())?;
        assert!(lock_window(dir.path()).is_err());
        drop(lock);
        let _lock = lock_window(dir.path())?;
        let path = dir.path().join("idle.sock");
        drop(UnixListener::bind(&path)?);
        let (listener, guard) = bind_idle(&path)?;
        assert!(bind_idle(&path).is_err());
        assert!(matches!(listener.accept(), Err(e) if e.kind()==io::ErrorKind::WouldBlock));
        fs::remove_file(&path)?;
        let _replacement = UnixListener::bind(&path)?;
        drop(guard);
        assert!(path.exists());
        Ok(())
    }
}
