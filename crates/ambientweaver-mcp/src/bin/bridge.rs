//! `ambientweaver-mcp` — an MCP stdio bridge to a running ambientWeaver window.
//!
//! MCP clients such as Claude Desktop spawn a command and talk JSON-RPC over stdin/stdout. The
//! mixer, however, lives in the ambientWeaver window (that is what keeps the human UI and the agent on
//! one authoritative state), so this binary forwards messages between stdio and the app's local
//! socket.
//!
//! ```text
//! ambientweaver-mcp                      # default socket (AMBIENTWEAVER_MCP_SOCKET or XDG_RUNTIME_DIR)
//! ambientweaver-mcp --socket /tmp/x.sock
//! ```
//!
//! Delivery is one direction per thread — stdin→app and app→stdout — because MCP is not
//! one-reply-per-line: notifications get no answer at all.
//!
//! Unix connects to the app's socket; other platforms connect to its loopback TCP port.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::ExitCode;

/// Where the app listens. The two halves are platform-specific, so each is rejected with a
/// sentence rather than mistaken for the other.
enum Destination {
    Socket(String),
    Tcp(String),
}

fn main() -> ExitCode {
    let mut destination: Option<Destination> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" | "-s" | "--tcp" => match args.next() {
                Some(value) if arg == "--tcp" => destination = Some(Destination::Tcp(value)),
                Some(value) => destination = Some(Destination::Socket(value)),
                None => return fail(&format!("{arg} needs a value")),
            },
            "--help" | "-h" => {
                println!(
                    "ambientweaver-mcp — MCP stdio bridge for ambientWeaver\n\n\
                     USAGE:\n  ambientweaver-mcp [--socket PATH | --tcp ADDR]\n\n\
                     Defaults: $AMBIENTWEAVER_MCP_SOCKET, then $XDG_RUNTIME_DIR/ambientweaver-mcp-<uid>.sock\n\
                     on Unix; $AMBIENTWEAVER_MCP_TCP or 127.0.0.1:7654 elsewhere. That is where a\n\
                     running ambientWeaver window listens. Disable MCP in the app with AMBIENTWEAVER_MCP=0."
                );
                return ExitCode::SUCCESS;
            }
            other => return fail(&format!("unknown argument {other:?}")),
        }
    }
    connect(destination)
}

#[cfg(unix)]
fn connect(destination: Option<Destination>) -> ExitCode {
    use std::os::unix::net::UnixStream;

    let path = match destination {
        Some(Destination::Socket(path)) => std::path::PathBuf::from(path),
        Some(Destination::Tcp(address)) => {
            return fail(&format!(
                "--tcp {address} is for platforms without a Unix socket; use --socket PATH"
            ));
        }
        None => match ambientweaver_mcp::default_socket_path() {
            Some(path) => path,
            None => return fail("this build has no default socket path; pass --socket PATH"),
        },
    };

    let stream = match UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(err) => {
            return fail(&format!(
                "cannot reach ambientWeaver at {}: {err}. Start the app first (AMBIENTWEAVER_MCP=1 ambientweaver).",
                path.display()
            ));
        }
    };
    let reader = match stream.try_clone() {
        Ok(clone) => clone,
        Err(err) => return fail(&format!("cannot clone the socket: {err}")),
    };
    bridge(reader, stream)
}

#[cfg(not(unix))]
fn connect(destination: Option<Destination>) -> ExitCode {
    use std::net::TcpStream;

    let address = match destination {
        Some(Destination::Tcp(address)) => address,
        Some(Destination::Socket(path)) => {
            return fail(&format!(
                "--socket {path} is Unix-only; use --tcp ADDR on this platform"
            ));
        }
        None => {
            std::env::var("AMBIENTWEAVER_MCP_TCP").unwrap_or_else(|_| "127.0.0.1:7654".to_owned())
        }
    };

    let stream = match TcpStream::connect(&address) {
        Ok(stream) => stream,
        Err(err) => {
            return fail(&format!(
                "cannot reach ambientWeaver at {address}: {err}. Start the app first (AMBIENTWEAVER_MCP=1)."
            ));
        }
    };
    let reader = match stream.try_clone() {
        Ok(clone) => clone,
        Err(err) => return fail(&format!("cannot clone the socket: {err}")),
    };
    bridge(reader, stream)
}

/// Close only our write half, so the app sees EOF while its replies can still arrive.
trait ShutdownWrite {
    fn shutdown_write(&self);
}

#[cfg(unix)]
impl ShutdownWrite for std::os::unix::net::UnixStream {
    fn shutdown_write(&self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }
}

#[cfg(not(unix))]
impl ShutdownWrite for std::net::TcpStream {
    fn shutdown_write(&self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }
}

/// Copy stdio to the app and answers back, one direction per thread.
fn bridge<R, W>(reader: R, mut to_app: W) -> ExitCode
where
    R: Read + Send + 'static,
    W: Write + ShutdownWrite,
{
    // App → stdout on its own thread, so notifications and replies never block each other.
    let pump = std::thread::spawn(move || {
        let mut stdout = std::io::stdout();
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if stdout
                .write_all(line.as_bytes())
                .and_then(|()| stdout.write_all(b"\n"))
                .and_then(|()| stdout.flush())
                .is_err()
            {
                break;
            }
        }
    });

    // stdin → app.
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if to_app
            .write_all(line.as_bytes())
            .and_then(|()| to_app.write_all(b"\n"))
            .and_then(|()| to_app.flush())
            .is_err()
        {
            break;
        }
    }

    // stdin closed: let the app see EOF, then wait for pending replies to flush.
    to_app.shutdown_write();
    let _ = pump.join();
    ExitCode::SUCCESS
}

fn fail(message: &str) -> ExitCode {
    eprintln!("ambientweaver-mcp: {message}");
    ExitCode::FAILURE
}
