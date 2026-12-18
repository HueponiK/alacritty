//! Automatic launches are separate from `msg create-window`: the caller supplies its own process
//! environment and must not exit until a compatible instance takes responsibility for the window.

use std::ffi::OsString;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fmt, fs};

use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType, sockopt};
use serde::{Deserialize, Serialize};

use super::{ALACRITTY_SOCKET_ENV, socket_dir, socket_prefix};
use crate::cli::{Options, SocketMessage};
use crate::config::{self, UiConfig};
use alacritty_terminal::tty;

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Launch {
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    config: Option<PathBuf>,
    display: Option<OsString>,
    wayland: bool,
    runtime_dir: Option<OsString>,
}

// Never include environment variables in --print-events or other debug output.
impl fmt::Debug for Launch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Launch").field("cwd", &self.cwd).finish_non_exhaustive()
    }
}

impl Launch {
    fn capture(options: &Options) -> io::Result<Self> {
        let cwd = env::current_dir()?;
        let config = options
            .config_file
            .clone()
            .or_else(|| config::installed_config("toml"))
            .or_else(|| config::installed_config("yml"))
            .map(|path| cwd.join(path));
        // Resolve terminfo using the caller's HOME and TERMINFO before any threads start.
        tty::setup_env();
        let env = env::vars_os()
            .filter(|(key, _)| {
                key != ALACRITTY_SOCKET_ENV
                    && key != "ALACRITTY_LOG"
                    && key != "XDG_ACTIVATION_TOKEN"
                    && key != "DESKTOP_STARTUP_ID"
            })
            .collect();
        let display = env::var_os("WAYLAND_DISPLAY").or_else(|| env::var_os("DISPLAY"));
        let wayland = env::var_os("WAYLAND_DISPLAY").is_some();
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR");
        Ok(Self { cwd, config, env, display, wayland, runtime_dir })
    }

    pub fn compatible(&self, config: &UiConfig) -> bool {
        let path = config.config_paths.first().and_then(|path| std::path::absolute(path).ok());
        self.config == path
            && self.wayland == env::var_os("WAYLAND_DISPLAY").is_some()
            && self.runtime_dir == env::var_os("XDG_RUNTIME_DIR")
            && self.display == env::var_os("WAYLAND_DISPLAY").or_else(|| env::var_os("DISPLAY"))
            && config.ipc_socket()
            && !config.debug.ref_test
            && config.window.embed.is_none()
    }

    pub fn apply_environment(&mut self, config: &UiConfig) {
        self.env.extend(config.env.iter().map(|(key, value)| (key.into(), value.into())));
        for key in [ALACRITTY_SOCKET_ENV, "ALACRITTY_LOG"] {
            if let Some(value) = env::var_os(key) {
                self.env.push((key.into(), value));
            }
        }
    }
}

/// Never send the caller's environment to a socket on the strength of its filename alone.
/// Comparing executable inodes also avoids handing off to a pre-upgrade protocol.
fn same_executable(stream: &UnixStream) -> bool {
    let Ok(peer) = sockopt::socket_peercred(stream) else { return false };
    if peer.uid != rustix::process::geteuid() {
        return false;
    }
    let Ok(other) = fs::metadata(format!("/proc/{}/exe", peer.pid.as_raw_nonzero())) else {
        return false;
    };
    fs::metadata("/proc/self/exe")
        .is_ok_and(|exe| exe.dev() == other.dev() && exe.ino() == other.ino())
}

const READY: u8 = 1;
const COMMIT: u8 = 2;
const TIMEOUT: Duration = Duration::from_secs(2);

fn connect(path: &Path) -> io::Result<UnixStream> {
    // A full listener backlog must not stall a normal invocation, even before SO_RCVTIMEO.
    let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
    let socket = net::socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
    net::connect(&socket, &SocketAddrUnix::new(path)?)?;
    let stream = UnixStream::from(socket);
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    Ok(stream)
}

/// Wait for the client's commitment on the IPC thread, not the rendering thread. If the client
/// timed out and started normally, even a late delivery must not run its command a second time.
pub(super) fn confirm(reader: &mut BufReader<&UnixStream>) -> bool {
    let mut stream = *reader.get_ref();
    let mut status = [0];
    same_executable(stream)
        && stream.write_all(&[READY]).is_ok()
        && reader.read_exact(&mut status).is_ok()
        && status[0] == COMMIT
}

pub fn try_reuse(options: &Options) -> io::Result<bool> {
    let preferred = env::var_os(ALACRITTY_SOCKET_ENV).map(PathBuf::from);
    let prefix = format!("{}-", socket_prefix());
    let sockets = fs::read_dir(socket_dir()).into_iter().flatten().flatten().filter_map(|entry| {
        let name = entry.file_name();
        let pid = name.to_str()?.strip_prefix(&prefix)?.strip_suffix(".sock")?;
        pid.parse::<u32>().ok()?;
        let path = entry.path();
        (Some(&path) != preferred.as_ref()).then_some(path)
    });

    let mut request: Option<Vec<u8>> = None;
    for path in preferred.iter().cloned().chain(sockets) {
        let Ok(mut stream) = connect(&path) else { continue };
        if !same_executable(&stream) {
            continue;
        }
        let data = match &request {
            Some(data) => data,
            None => {
                let Ok(launch) = Launch::capture(options) else { return Ok(false) };
                let mut window = options.window_options.clone();
                window.activation_token = env::var("XDG_ACTIVATION_TOKEN")
                    .or_else(|_| env::var("DESKTOP_STARTUP_ID"))
                    .ok();
                let message = SocketMessage::Launch(window, Box::new(launch));
                // Non-UTF-8 paths cannot be encoded in the existing JSON window protocol.
                let Ok(mut data) = serde_json::to_vec(&message) else { return Ok(false) };
                data.push(b'\n');
                request.insert(data)
            },
        };
        let mut status = [0];
        if stream.write_all(data).is_err()
            || stream.read_exact(&mut status).is_err()
            || status[0] != READY
        {
            continue;
        }
        // From this point on, retry only on an explicit refusal. Losing a reply is not evidence
        // that a side-effecting command didn't run.
        stream.write_all(&[COMMIT])?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let result: Option<Result<(), String>> = serde_json::from_reader(stream)?;
        if let Some(result) = result {
            return result.map(|()| true).map_err(io::Error::other);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_launch_is_not_executed() {
        let (client, server) = UnixStream::pair().unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(!confirm(&mut BufReader::new(&server)));
    }
}
