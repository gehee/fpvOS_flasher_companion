//! Run one command on the stock P1 AIO over SSH, feeding it a stream.
//!
//! Stock runs dropbear 2019.78 as root with BETAFPV's password, which the user
//! types in; it is used for this one connection and never stored. The P1 AIO
//! install is a single `exec` whose standard input is the install bundle (a
//! tar the unit unpacks with `tar -xf -`) and whose output is a few lines of
//! progress, so that is all this does: connect, authenticate, exec, stream the
//! input, collect the output and the exit status.
//!
//! The connection is whatever socket the caller has: one end of the userspace
//! tunnel (`net::Tunnel`) or, in tests, a TCP socket. libssh2 reads and writes
//! the socket itself, so it must be a real one.
//!
//! The host key is not checked against anything: the unit is at the other end
//! of a USB cable the app just enumerated, and stock regenerates its key. Its
//! SHA-256 fingerprint is reported for the log.

use std::io::{Read, Write};
use std::time::Duration;

use ssh2::{ExtendedData, HashType, MethodType, Session};

/// A socket libssh2 can use.
#[cfg(unix)]
pub trait Socket: std::os::fd::AsRawFd + 'static {}
#[cfg(unix)]
impl<T: std::os::fd::AsRawFd + 'static> Socket for T {}
#[cfg(windows)]
pub trait Socket: std::os::windows::io::AsRawSocket + 'static {}
#[cfg(windows)]
impl<T: std::os::windows::io::AsRawSocket + 'static> Socket for T {}

/// Host-key algorithms, most preferred first. Stock's 2019 dropbear offers
/// `ssh-rsa` (SHA-1); OpenSSH clients now need `-o HostKeyAlgorithms=+ssh-rsa`
/// for it, so it is named here explicitly.
const HOST_KEY_METHODS: &str = "ssh-ed25519,ecdsa-sha2-nistp256,rsa-sha2-512,rsa-sha2-256,ssh-rsa";

/// One blocking libssh2 call may take this long before it gives up.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the command may run without a word before it is given up on.
/// The P1 AIO installer says nothing while it erases, writes and reads back a
/// partition (minutes on NOR): silence is not a failure, and giving up closes
/// the session under a unit that is still writing.
const QUIET_LIMIT: Duration = Duration::from_secs(20 * 60);

const UPLOAD_CHUNK: usize = 32 * 1024;

/// What happened while the command ran.
pub enum Event<'a> {
    /// The server's host-key fingerprint (SHA-256, hex).
    HostKey(&'a str),
    /// This many bytes of the input have been sent.
    Sent(u64),
    /// A line of the command's output (stdout and stderr merged).
    Line(&'a str),
    /// The command has said nothing for this many seconds; still waiting.
    Quiet(u64),
}

/// The command's result.
#[derive(Debug)]
pub struct Output {
    pub exit_status: i32,
    pub text: String,
}

/// What a refused password is reported as (the window then asks for one).
pub const PASSWORD_REFUSED: &str = "the unit did not accept the password";

/// Connect over `socket`, log in as `user` with `password`, run `command`
/// with `input` as its standard input (if any), and return its output.
pub fn run<S: Socket>(
    socket: S,
    user: &str,
    password: &str,
    command: &str,
    input: Option<&mut dyn Read>,
    on_event: &mut dyn FnMut(Event),
) -> Result<Output, String> {
    run_within(socket, user, password, command, input, on_event, CALL_TIMEOUT, QUIET_LIMIT)
}

/// `run`, with how long one call may block and how long the command may stay
/// silent.
#[allow(clippy::too_many_arguments)]
fn has_ssh_rsa(sess: &Session) -> bool {
    sess.supported_algs(MethodType::HostKey).map(|v| v.contains(&"ssh-rsa")).unwrap_or(false)
}

fn run_within<S: Socket>(
    socket: S,
    user: &str,
    password: &str,
    command: &str,
    input: Option<&mut dyn Read>,
    on_event: &mut dyn FnMut(Event),
    call_timeout: Duration,
    quiet_limit: Duration,
) -> Result<Output, String> {
    let mut sess = Session::new().map_err(|e| format!("ssh: {e}"))?;
    sess.set_tcp_stream(socket);
    sess.set_timeout(call_timeout.as_millis() as u32);
    // A build without ssh-rsa cannot talk to stock (its only host key):
    // say that, not a failed handshake.
    if !has_ssh_rsa(&sess) {
        return Err("this build of the app lacks the ssh-rsa host key stock's SSH server needs (built without LIBSSH2_RSA_SHA1_ENABLE): nothing was sent".into());
    }
    sess.method_pref(MethodType::HostKey, HOST_KEY_METHODS)
        .map_err(|e| format!("ssh host-key methods: {e}"))?;
    sess.handshake().map_err(|e| {
        // what each side can do, for the log: a failed key exchange is
        // most often no method in common
        let ours = |m| sess.supported_algs(m).map(|v| v.join(",")).unwrap_or_else(|e| format!("? ({e})"));
        format!(
            "ssh handshake: {e}; the unit is \"{}\"; this app offers key exchange {} and host keys {}",
            sess.banner().unwrap_or("(no banner)"),
            ours(MethodType::Kex),
            ours(MethodType::HostKey)
        )
    })?;
    if let Some(hash) = sess.host_key_hash(HashType::Sha256) {
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        on_event(Event::HostKey(&hex));
    }
    sess.userauth_password(user, password).map_err(|e| {
        if e.code() == ssh2::ErrorCode::Session(-18) {
            // LIBSSH2_ERROR_AUTHENTICATION_FAILED
            PASSWORD_REFUSED.to_string()
        } else {
            format!("ssh login: {e}")
        }
    })?;
    if !sess.authenticated() {
        return Err(PASSWORD_REFUSED.into());
    }

    let mut ch = sess.channel_session().map_err(|e| format!("ssh channel: {e}"))?;
    ch.handle_extended_data(ExtendedData::Merge).map_err(|e| format!("ssh channel: {e}"))?;
    ch.exec(command).map_err(|e| format!("ssh exec: {e}"))?;

    if let Some(input) = input {
        let mut buf = vec![0u8; UPLOAD_CHUNK];
        let mut sent: u64 = 0;
        loop {
            let n = input.read(&mut buf).map_err(|e| format!("reading the input: {e}"))?;
            if n == 0 {
                break;
            }
            ch.write_all(&buf[..n]).map_err(|e| format!("ssh send: {e}"))?;
            sent += n as u64;
            on_event(Event::Sent(sent));
        }
        ch.flush().map_err(|e| format!("ssh send: {e}"))?;
    }
    ch.send_eof().map_err(|e| format!("ssh send: {e}"))?;

    let mut text = String::new();
    let mut pending = String::new();
    let mut buf = vec![0u8; 4096];
    let mut quiet_since = std::time::Instant::now();
    loop {
        let n = match ch.read(&mut buf) {
            Ok(n) => n,
            // No output within one call's time: the command is busy, not gone.
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                let quiet = quiet_since.elapsed();
                if quiet >= quiet_limit {
                    return Err(format!(
                        "the unit said nothing for {} s while the command ran (ssh receive: {e})",
                        quiet.as_secs()
                    ));
                }
                on_event(Event::Quiet(quiet.as_secs()));
                continue;
            }
            Err(e) => return Err(format!("ssh receive: {e}")),
        };
        if n == 0 {
            break;
        }
        quiet_since = std::time::Instant::now();
        let chunk = String::from_utf8_lossy(&buf[..n]);
        text.push_str(&chunk);
        pending.push_str(&chunk);
        while let Some(i) = pending.find('\n') {
            let line: String = pending.drain(..=i).collect();
            on_event(Event::Line(line.trim_end_matches(['\r', '\n'])));
        }
    }
    if !pending.is_empty() {
        on_event(Event::Line(pending.trim_end()));
    }
    ch.wait_close().map_err(|e| format!("ssh close: {e}"))?;
    let exit_status = ch.exit_status().map_err(|e| format!("ssh exit status: {e}"))?;
    let _ = sess.disconnect(None, "done", None);
    Ok(Output { exit_status, text })
}

// ---- tests -----------------------------------------------------------------
//
// Against a real dropbear, ideally stock's own: set FPVOS_SSH_TEST to
// "host:port:user:password" and run `cargo test ssh:: -- --ignored`. The
// tests run each case both over a TCP socket and over a socket pair relayed
// to it (what the userspace tunnel hands libssh2).

#[cfg(test)]
mod tests {
    use super::*;

    /// Stock's dropbear 2019.78 has an RSA host key and signs with SHA-1
    /// only: without ssh-rsa every handshake with a real unit fails.
    #[test]
    fn the_build_has_stocks_host_key_method() {
        assert!(has_ssh_rsa(&Session::new().unwrap()), "libssh2 was built without LIBSSH2_RSA_SHA1_ENABLE (.cargo/config.toml)");
    }
    use std::net::TcpStream;

    fn target() -> Option<(String, String, String)> {
        let v = std::env::var("FPVOS_SSH_TEST").ok()?;
        let mut it = v.splitn(4, ':');
        let (host, port, user, pass) = (it.next()?, it.next()?, it.next()?, it.next()?);
        Some((format!("{host}:{port}"), user.into(), pass.into()))
    }

    /// A socket pair whose far end is relayed to `tcp`.
    #[cfg(unix)]
    fn relayed(tcp: TcpStream) -> std::os::unix::net::UnixStream {
        use std::os::unix::net::UnixStream;
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (mut a_r, mut a_w) = (theirs.try_clone().unwrap(), theirs);
        let (mut b_r, mut b_w) = (tcp.try_clone().unwrap(), tcp);
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut a_r, &mut b_w);
            let _ = b_w.shutdown(std::net::Shutdown::Write);
        });
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut b_r, &mut a_w);
            let _ = a_w.shutdown(std::net::Shutdown::Write);
        });
        ours
    }

    fn check(socket_kind: &str, run_it: &dyn Fn(&str, Option<&mut dyn Read>) -> Result<Output, String>) {
        // Exit status and merged stderr.
        let out = run_it("echo out; echo err >&2; exit 3", None).expect(socket_kind);
        assert_eq!(out.exit_status, 3, "{socket_kind}");
        assert!(out.text.contains("out") && out.text.contains("err"), "{socket_kind}: {}", out.text);

        // A multi-megabyte input, as the install bundle is, arrives whole.
        let data: Vec<u8> = (0..6_000_000u32).map(|i| (i * 31 + 7) as u8).collect();
        let mut input: &[u8] = &data;
        let out = run_it("wc -c", Some(&mut input)).expect(socket_kind);
        assert_eq!(out.exit_status, 0, "{socket_kind}");
        assert_eq!(out.text.trim(), data.len().to_string(), "{socket_kind}");
    }

    #[test]
    #[ignore = "needs FPVOS_SSH_TEST=host:port:user:password (a dropbear)"]
    fn runs_commands_on_a_real_dropbear() {
        let Some((addr, user, pass)) = target() else {
            panic!("set FPVOS_SSH_TEST=host:port:user:password");
        };
        check("tcp", &|cmd, input| {
            let s = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
            run(s, &user, &pass, cmd, input, &mut |_| {})
        });
        #[cfg(unix)]
        check("socket pair", &|cmd, input| {
            let s = relayed(TcpStream::connect(&addr).map_err(|e| e.to_string())?);
            run(s, &user, &pass, cmd, input, &mut |_| {})
        });
    }

    /// The installer says nothing while it writes a partition: silence past
    /// one call's timeout is waited through and noted, and only silence past
    /// the limit ends the run.
    #[test]
    #[ignore = "needs FPVOS_SSH_TEST=host:port:user:password (a dropbear)"]
    fn a_quiet_command_is_waited_for() {
        let Some((addr, user, pass)) = target() else {
            panic!("set FPVOS_SSH_TEST=host:port:user:password");
        };
        let (call, long, short) = (Duration::from_secs(1), Duration::from_secs(60), Duration::from_secs(2));
        let mut quiet = 0;
        let s = TcpStream::connect(&addr).unwrap();
        let out = run_within(s, &user, &pass, "echo a; sleep 4; echo b; exit 5", None, &mut |e| {
            if let Event::Quiet(_) = e {
                quiet += 1;
            }
        }, call, long)
        .expect("a quiet command");
        assert_eq!(out.exit_status, 5);
        assert!(out.text.contains('a') && out.text.contains('b'), "{}", out.text);
        assert!(quiet >= 2, "quiet noted {quiet} times");
        let s = TcpStream::connect(&addr).unwrap();
        let err = run_within(s, &user, &pass, "sleep 8", None, &mut |_| {}, call, short).unwrap_err();
        assert!(err.contains("said nothing for"), "{err}");
    }

    #[test]
    #[ignore = "needs FPVOS_SSH_TEST=host:port:user:password (a dropbear)"]
    fn a_wrong_password_is_named() {
        let Some((addr, user, _)) = target() else {
            panic!("set FPVOS_SSH_TEST=host:port:user:password");
        };
        let s = TcpStream::connect(&addr).unwrap();
        let err = run(s, &user, "definitely-wrong", "true", None, &mut |_| {}).unwrap_err();
        assert!(err.contains("did not accept the password"), "{err}");
    }
}
