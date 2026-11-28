//! Headless OAuth login for pi's provider flows.
//!
//! `pi auth login <provider>` requires an interactive terminal
//! (`stdin.isTTY && stdout.isTTY`), but everything else is self-contained:
//! pi prints the sign-in URL and opens the browser itself (shell-less
//! `rundll32`/`open`/`xdg-open`), waits for the loopback callback or device
//! polling, and writes the credential to auth.json. So pido runs it inside a
//! pseudo-terminal that nobody renders: the process sees TTYs and completes,
//! while the captured output drives a small progress card in the settings
//! window. Four flows (anthropic, github-copilot, openai-codex, radius) ask
//! one question on the way — paste an authorization code or pick a method —
//! and the card forwards a single line into the PTY to answer it.
//!
//! The pump mirrors alacritty's own event loop: one thread owns the PTY,
//! polls read/write/child-exit tokens, and drains a command channel for the
//! card's answer line and cancel button.

use std::io::{ErrorKind, Read, Write};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::WindowSize;

use crate::client::PiCommand;
use alacritty_terminal::tty::{self, EventedPty, EventedReadWrite, Options, Pty, Shell};
use polling::{Event as PollEvent, Events, PollMode, Poller};

/// Poll cadence, so queued commands run even when the PTY is quiet.
const POLL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
/// Poll tokens the PTY backends register under. The constants live inside
/// alacritty (pub(crate) on unix, pub on Windows) with these exact values.
#[cfg(windows)]
const TOKEN_READ_WRITE: usize = tty::PTY_READ_WRITE_TOKEN;
#[cfg(windows)]
const TOKEN_CHILD: usize = tty::PTY_CHILD_EVENT_TOKEN;
#[cfg(not(windows))]
const TOKEN_READ_WRITE: usize = 0;
#[cfg(not(windows))]
const TOKEN_CHILD: usize = 1;
/// How many output lines the card keeps.
const LINE_LIMIT: usize = 40;

/// Commands the settings card can send a running login.
enum Command {
    /// Forward one answer line (Enter included).
    Send(String),
    /// Kill the login process.
    Cancel,
}

/// What the pump has captured so far, mirrored out for the UI ticker.
#[derive(Clone, Default)]
pub struct PumpState {
    /// Output lines, ANSI stripped, oldest first (bounded).
    pub lines: Vec<String>,
    /// Set once the login process has exited.
    pub exit: Option<Result<(), String>>,
}

/// A running (or finished) `pi auth login` inside a headless PTY.
pub struct LoginPump {
    shared: Arc<Mutex<PumpState>>,
    commands: Mutex<Option<mpsc::Sender<Command>>>,
}

impl LoginPump {
    /// The captured output; poll this rather than blocking.
    pub fn snapshot(&self) -> PumpState {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Forward one answer line into the PTY (as if typed, Enter included).
    /// A no-op error once the login has finished.
    pub fn send_line(&self, line: &str) -> Result<(), String> {
        let guard = self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*guard {
            Some(sender) => sender
                .send(Command::Send(line.to_string()))
                .map_err(|error| {
                    let _ = error;
                    "login already finished".to_string()
                }),
            None => Err("login already finished".to_string()),
        }
    }

    /// Kill the login process; the pump then reports the cancelled exit.
    pub fn cancel(&self) {
        let guard = self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(sender) = &*guard {
            let _ = sender.send(Command::Cancel);
        }
    }
}

/// Spawn `pi auth login <provider>` in a headless PTY and start pumping its
/// output into the returned handle. The resolved [`PiCommand`] is used
/// verbatim — the bundled form (`node <cli.js>`) is a real executable on
/// every platform, and the user-installed Windows shim still goes through
/// `cmd /C` because `CreateProcess` cannot exec a `.cmd` alone.
pub fn spawn_pi_login(command: &PiCommand, provider: &str) -> Result<LoginPump, String> {
    let provider = provider.trim();
    if provider.is_empty() || provider.contains(char::is_whitespace) {
        return Err("invalid provider id".to_string());
    }
    let is_windows_shim = cfg!(windows)
        && matches!(
            command.program.extension().and_then(|ext| ext.to_str()),
            Some("cmd") | Some("bat")
        );
    let (shell_program, shell_args) = if is_windows_shim {
        (
            "cmd.exe".to_string(),
            [
                Some("/C".to_string()),
                Some(command.program.display().to_string()),
            ]
            .into_iter()
            .flatten()
            .chain(command.args.iter().cloned())
            .chain([
                "auth".to_string(),
                "login".to_string(),
                provider.to_string(),
            ])
            .collect::<Vec<_>>(),
        )
    } else {
        (
            command.program.display().to_string(),
            command
                .args
                .iter()
                .cloned()
                .chain([
                    "auth".to_string(),
                    "login".to_string(),
                    provider.to_string(),
                ])
                .collect::<Vec<_>>(),
        )
    };

    // A pi resolved outside `PATH` needs its own `node`/runtime directory:
    // prepend the program's parent (and for the bundle form, the cli.js's
    // directory too) like the session spawner does; both PTY backends merge
    // this map over the inherited environment.
    let mut env = std::collections::HashMap::new();
    let mut dirs = Vec::new();
    if let Some(dir) = command
        .program
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
    {
        dirs.push(dir.to_path_buf());
    }
    if let Some(entry) = command.args.first()
        && let Some(dir) = std::path::Path::new(entry).parent()
        && !dir.as_os_str().is_empty()
    {
        dirs.push(dir.to_path_buf());
    }
    if !dirs.is_empty()
        && let Ok(path) = std::env::join_paths(dirs.into_iter().chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        && let Some(path) = path.to_str()
    {
        env.insert("PATH".to_string(), path.to_string());
    }

    let options = Options {
        shell: Some(Shell::new(shell_program, shell_args)),
        working_directory: std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(std::path::PathBuf::from)),
        drain_on_exit: true,
        env,
        #[cfg(target_os = "windows")]
        escape_args: true,
    };
    let mut pty = tty::new(
        &options,
        WindowSize {
            num_lines: 30,
            num_cols: 100,
            cell_width: 8,
            cell_height: 16,
        },
        0,
    )
    .map_err(|error| error.to_string())?;

    let shared = Arc::new(Mutex::new(PumpState::default()));
    let (sender, receiver) = mpsc::channel::<Command>();
    let pump_shared = Arc::clone(&shared);
    std::thread::Builder::new()
        .name("pi-oauth-login".to_string())
        .spawn(move || pump_loop(&mut pty, pump_shared, receiver))
        .map_err(|error| error.to_string())?;
    Ok(LoginPump {
        shared,
        commands: Mutex::new(Some(sender)),
    })
}

/// The PTY pump: alacritty's event loop shapes minus the terminal grid.
/// Reads output into `shared`, writes queued answer lines, and records the
/// exit status when the child dies (cancel included).
fn pump_loop(pty: &mut Pty, shared: Arc<Mutex<PumpState>>, commands: mpsc::Receiver<Command>) {
    let poller = match Poller::new() {
        Ok(poller) => Arc::new(poller),
        Err(error) => {
            set_exit(&shared, Err(error.to_string()));
            return;
        }
    };
    // Registration is unsafe for the same reason alacritty's is: the handles
    // must stay alive until deregistered — the PTY outlives this loop.
    let mut interest = PollEvent::readable(0);
    if let Err(error) = unsafe { pty.register(&poller, interest, PollMode::Level) } {
        set_exit(&shared, Err(error.to_string()));
        return;
    }
    let mut events = Events::with_capacity(std::num::NonZeroUsize::new(16).expect("non-zero"));
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 8192];

    loop {
        // Queue-side work first, so answers and cancels land even while the
        // PTY is quiet.
        let mut cancelled = false;
        loop {
            match commands.try_recv() {
                Ok(Command::Send(line)) => {
                    pending.extend_from_slice(format!("{line}\r").as_bytes())
                }
                Ok(Command::Cancel) => {
                    cancelled = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        if cancelled {
            kill_child(pty);
        }

        if !pending.is_empty() && !interest.writable {
            interest.writable = true;
            if let Err(error) = pty.reregister(&poller, interest, PollMode::Level) {
                set_exit(&shared, Err(error.to_string()));
                return;
            }
        }

        events.clear();
        if let Err(error) = poller.wait(&mut events, Some(POLL_TIMEOUT))
            && error.kind() != ErrorKind::Interrupted
        {
            set_exit(&shared, Err(error.to_string()));
            return;
        }

        for event in events.iter() {
            match event.key {
                TOKEN_CHILD => {
                    if let Some(tty::ChildEvent::Exited(status)) = pty.next_child_event() {
                        // Whatever the pipe still holds is the tail of the
                        // output; take it before reporting.
                        drain_readable(pty, &mut buf, &shared);
                        let exit = match status {
                            Some(status) if status.success() => Ok(()),
                            Some(status) => Err(format!("exit code {status}")),
                            None => Err("login process vanished".to_string()),
                        };
                        let _ = pty.deregister(&poller);
                        set_exit(&shared, exit);
                        return;
                    }
                }
                TOKEN_READ_WRITE => {
                    if event.is_interrupt() {
                        continue;
                    }
                    if event.readable {
                        drain_readable(pty, &mut buf, &shared);
                    }
                    if event.writable && !pending.is_empty() {
                        match pty.writer().write_all(&pending) {
                            Ok(()) => pending.clear(),
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    ErrorKind::WouldBlock | ErrorKind::Interrupted
                                ) => {}
                            Err(error) => {
                                set_exit(&shared, Err(error.to_string()));
                                let _ = pty.deregister(&poller);
                                return;
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if pending.is_empty() && interest.writable {
            interest.writable = false;
            if let Err(error) = pty.reregister(&poller, interest, PollMode::Level) {
                set_exit(&shared, Err(error.to_string()));
                return;
            }
        }
    }
}

/// Read whatever the PTY currently holds into `shared` as clean lines.
fn drain_readable(pty: &mut Pty, buf: &mut [u8], shared: &Arc<Mutex<PumpState>>) {
    let mut leftover = String::new();
    loop {
        match pty.reader().read(buf) {
            Ok(0) => break,
            Ok(count) => {
                leftover.push_str(&String::from_utf8_lossy(&buf[..count]));
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for line in drain_lines(&mut leftover) {
                    guard.push_line(line);
                }
            }
            Err(error) => match error.kind() {
                // Caught up on the pipe, or the unix master said goodbye to
                // the client — the child-exit token finishes the story.
                ErrorKind::WouldBlock | ErrorKind::Interrupted => break,
                _ => {
                    if cfg!(target_os = "linux") && error.raw_os_error() == Some(libc::EIO) {
                        break;
                    }
                    set_exit(shared, Err(error.to_string()));
                    break;
                }
            },
        }
    }
    if !leftover.trim().is_empty() {
        let mut guard = shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.push_line(strip_ansi(leftover.trim()));
    }
}

fn set_exit(shared: &Arc<Mutex<PumpState>>, exit: Result<(), String>) {
    let mut guard = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.exit.is_none() {
        guard.exit = Some(exit);
    }
}

fn kill_child(pty: &mut Pty) {
    #[cfg(windows)]
    {
        let handle = pty.child_watcher().raw_handle();
        if !handle.is_null() {
            unsafe { windows_sys::Win32::System::Threading::TerminateProcess(handle, 1) };
        }
    }
    #[cfg(not(windows))]
    unsafe {
        libc::kill(pty.child().id() as i32, libc::SIGKILL);
    }
}

impl PumpState {
    fn push_line(&mut self, line: String) {
        if self.lines.len() >= LINE_LIMIT {
            let overflow = self.lines.len() + 1 - LINE_LIMIT;
            self.lines.drain(..overflow);
        }
        self.lines.push(line);
    }
}

/// Split complete lines out of `leftover`, leaving the trailing partial line.
fn drain_lines(leftover: &mut String) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(position) = leftover.find(['\n', '\r']) {
        let line = leftover[..position].to_string();
        // Skip over the whole CRLF pair when both are present.
        let skip = if leftover[position..].starts_with("\r\n") {
            2
        } else {
            1
        };
        leftover.drain(..position + skip);
        if !line.trim().is_empty() {
            lines.push(strip_ansi(&line));
        }
    }
    lines
}

/// Remove ANSI escape sequences (CSI/OSC runs and lone ESC) from a line.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(current) = chars.next() {
        if current != '\u{1b}' {
            out.push(current);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                // CSI: parameter/intermediate bytes, then a final @-~.
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC: runs to BEL or ESC \.
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
            }
            // Two-character escapes (ESC 7, ESC (B …): drop the partner too.
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// The sign-in URL pi printed for an `auth_url` flow, if any: the URL sits
/// alone on its line right after "Open this URL to sign in:".
pub fn parse_login_url(lines: &[String]) -> Option<String> {
    lines.iter().rev().find_map(|line| {
        let line = line.trim();
        line.starts_with("https://")
            .then(|| {
                let end = line.find(char::is_whitespace).unwrap_or(line.len());
                line[..end].to_string()
            })
            .filter(|url| url.len() > 8)
    })
}

/// The verification URI and user code of a device-code flow, if any.
pub fn parse_device_code(lines: &[String]) -> Option<(String, String)> {
    lines.iter().rev().find_map(|line| {
        let marker = " and enter code: ";
        let position = line.find(marker)?;
        let uri = line[..position].trim().strip_prefix("Open ")?.to_string();
        let code = line[position + marker.len()..].trim().to_string();
        (!uri.is_empty() && !code.is_empty()).then_some((uri, code))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_sgr_osc_and_lone_escapes() {
        assert_eq!(strip_ansi("\u{1b}[32mok\u{1b}[0m"), "ok");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}body"), "body");
        assert_eq!(
            strip_ansi("\u{1b}]8;;https://x\u{1b}\\link\u{1b}[0m"),
            "link"
        );
        assert_eq!(strip_ansi("a\u{1b}7b"), "ab");
        assert_eq!(strip_ansi("plain text"), "plain text");
        // Cursor moves with digits and semicolons disappear entirely.
        assert_eq!(strip_ansi("\u{1b}[2;3Hhi"), "hi");
    }

    #[test]
    fn drain_lines_splits_and_keeps_the_partial_tail() {
        let mut leftover = "one\r\ntwo\nthree".to_string();
        assert_eq!(drain_lines(&mut leftover), vec!["one", "two"]);
        assert_eq!(leftover, "three");
        assert!(drain_lines(&mut leftover).is_empty());
    }

    #[test]
    fn push_line_bounds_the_buffer() {
        let mut state = PumpState::default();
        for index in 0..(LINE_LIMIT + 5) {
            state.push_line(format!("{index}"));
        }
        assert_eq!(state.lines.len(), LINE_LIMIT);
        assert_eq!(state.lines[0], "5");
    }

    #[test]
    fn parse_login_url_reads_the_last_printed_url() {
        let lines = vec![
            "Open this URL to sign in:".to_string(),
            "  https://accounts.example.com/oauth?x=1".to_string(),
            "Waiting...".to_string(),
        ];
        assert_eq!(
            parse_login_url(&lines).as_deref(),
            Some("https://accounts.example.com/oauth?x=1")
        );
        assert_eq!(parse_login_url(&["no url here".to_string()]), None);
    }

    #[test]
    fn parse_device_code_reads_uri_and_code() {
        let lines = vec![
            "Open https://github.com/login/device and enter code: ABCD-1234".to_string(),
            "Waiting for authentication...".to_string(),
        ];
        assert_eq!(
            parse_device_code(&lines),
            Some((
                "https://github.com/login/device".to_string(),
                "ABCD-1234".to_string()
            ))
        );
        assert_eq!(parse_device_code(&["nothing".to_string()]), None);
    }
}
