//! The client side of the line protocol, for the CLI: hooks, `pane-attach`
//! and `doctor`.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use deck_proto::{
    ClientFrame, ClientKind, Command, Hello, HelloAnswer, MAX_LINE, Outcome, Request, ServerFrame,
};

pub struct Conn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    deadline: Instant,
    next_id: u64,
    pub hello: HelloAnswer,
}

impl Conn {
    /// Connect and say hello. Every read and write must finish by `deadline`.
    pub fn open(sock: &Path, client: ClientKind, deadline: Instant) -> Result<Self, String> {
        let stream = UnixStream::connect(sock)
            .map_err(|e| format!("cannot reach deckd at {}: {e}", sock.display()))?;
        let writer = stream.try_clone().map_err(|e| e.to_string())?;
        let mut conn = Self {
            reader: BufReader::new(stream),
            writer,
            deadline,
            next_id: 1,
            hello: HelloAnswer {
                ok: false,
                proto: 0,
                version: String::new(),
                build: String::new(),
                boot: 0,
                resumed: false,
                why: None,
            },
        };
        conn.send(&ClientFrame::Hello(Hello::new(client)))?;
        match conn.read()? {
            ServerFrame::Hello(h) if h.ok => conn.hello = h,
            ServerFrame::Hello(h) => {
                return Err(h.why.unwrap_or_else(|| "deckd refused the hello".into()));
            }
            _ => return Err("deckd did not answer the hello".into()),
        }
        Ok(conn)
    }

    /// Send one command and wait for its answer. Events are skipped.
    pub fn call(&mut self, req: Request) -> Result<serde_json::Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&ClientFrame::Command(Command { id, req }))?;
        loop {
            if let ServerFrame::Answer(a) = self.read()? {
                if a.id == id {
                    return match a.outcome {
                        Outcome::Ok(v) => Ok(v),
                        Outcome::Err(e) => Err(e),
                    };
                }
            }
        }
    }

    fn left(&self) -> Result<Duration, String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err("deckd did not answer in time".into())
        } else {
            Ok(left)
        }
    }

    fn send(&mut self, frame: &ClientFrame) -> Result<(), String> {
        self.writer
            .set_write_timeout(Some(self.left()?))
            .map_err(|e| e.to_string())?;
        let mut line = frame.to_line();
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .map_err(|e| e.to_string())
    }

    fn read(&mut self) -> Result<ServerFrame, String> {
        let left = self.left()?;
        self.reader
            .get_ref()
            .set_read_timeout(Some(left))
            .map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        let n = (&mut self.reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut buf)
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("deckd closed the connection".into());
        }
        let line = std::str::from_utf8(&buf).map_err(|e| e.to_string())?;
        ServerFrame::parse(line.trim_end()).map_err(|e| e.to_string())
    }
}
