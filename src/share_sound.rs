//! Local, one-session permission to send a selected Linux output. The seat
//! still authenticates the screen session and waits for the viewer's opt-in.
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const ZENITY: &str = "/usr/bin/zenity";
const POLL: Duration = Duration::from_millis(20);

fn output_name() -> io::Result<String> {
    let output = Command::new("/usr/bin/pactl")
        .arg("get-default-sink")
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

struct StopDialog(Child);
impl Drop for StopDialog {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn authorise(
    path: PathBuf,
    sink: &str,
    deadline: Instant,
    mut visible: impl FnMut(bool) -> io::Result<bool>,
) -> io::Result<()> {
    // Never unlink an existing grant to make room for a second one.
    let listener = UnixListener::bind(&path)?;
    let _socket = SocketPath(path.clone(), fs::symlink_metadata(&path)?.ino());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let mut agent = loop {
        if Instant::now() >= deadline || !visible(false)? {
            return Ok(());
        }
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(e) => return Err(e),
        }
    };
    drop(listener);
    if Instant::now() >= deadline || !visible(false)? {
        return Ok(());
    }
    agent.set_nonblocking(true)?;
    writeln!(agent, "SOUND1 {sink}")?;
    let mut sharing = false;
    while (sharing || Instant::now() < deadline) && visible(sharing)? {
        let mut ack = [0];
        match agent.read(&mut ack) {
            Ok(0) => break,
            Ok(1) if ack[0] == b'1' && !sharing => sharing = true,
            Ok(_) => return Err(io::Error::other("Unexpected sound permission response.")),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(e) => return Err(e),
        }
    }
    // Dropping the accepted connection revokes the grant, including when
    // the dialog was dismissed, the deadline elapsed or an I/O call failed.
    Ok(())
}

pub(crate) fn require_idle_seat() -> io::Result<()> {
    use plugged_in_seat_client::{SeatClient, UnixSeatClient};
    let status = UnixSeatClient::default_user()
        .ok_or_else(|| io::Error::other("No local seat."))?
        .status()
        .map_err(|_| io::Error::other("Could not check the local seat."))?;
    if status.active_session.is_some() || status.active_screen_session.is_some() {
        return Err(io::Error::other(
            "Disconnect the current session first. Then allow sound before reconnecting.",
        ));
    }
    Ok(())
}

fn prompt() -> io::Result<()> {
    require_idle_seat()?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| io::Error::other("No graphical login session."))?;
    let path = socket_path(Path::new(&runtime))?;
    let sink = output_name()?;
    let question = Command::new(ZENITY)
        .args(["--question", "--title=Plugged In", "--width=450", "--default-cancel",
               "--no-markup", "--ok-label=Allow once", "--cancel-label=Cancel", "--text"])
        .arg(format!(
            "Share computer sound with the next approved screen session?\n\n\
             This includes all apps and notifications playing through {sink}. The microphone stays off.\n\n\
             Connect on the Mac and click Play sound within 90 seconds. You can stop sound here at any time."
        )).status()?;
    if !question.success() {
        return Ok(());
    }

    require_idle_seat()?;
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut dialog = StopDialog(Command::new(ZENITY)
        .args(["--progress", "--title=Plugged In · Computer sound", "--width=430", "--pulsate",
               "--auto-close", "--cancel-label=Stop sound",
               "--text=Waiting for the next screen session. Connect on the Mac and click Play sound within 90 seconds."])
        .stdin(Stdio::piped()).spawn()?);
    let mut updated = false;
    authorise(path, &sink, deadline, |sharing| {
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
        let _ = Command::new(ZENITY)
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
            path.clone(),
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
        authorise(path.clone(), "test", Instant::now(), |_| {
            panic!("already expired")
        })?;
        assert!(!path.exists());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750))?;
        assert!(socket_path(&dir).is_err());
        fs::remove_dir(dir)
    }
}
