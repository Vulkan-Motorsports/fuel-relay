//! The connection to the relay, on its own thread so a slow network never delays reading.

use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread;
use std::time::{Duration, Instant};

use fuel_relay_core::access::is_key;
use fuel_relay_core::protocol::{
    CLOSE_REPLACED, FromClient, Join, PUBLISH_PATH, SUBPROTOCOL, ToClient,
};
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::HandshakeError;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error, Message, WebSocket};

use crate::relay::Relay;

const TIMEOUT: Duration = Duration::from_secs(10);
/// How long to listen before looking for something to send.
const LISTEN: Duration = Duration::from_millis(200);
/// Pings show that the connection still works. Cloudflare answers them without counting them.
const PING_EVERY: Duration = Duration::from_secs(30);
const SILENT_FOR: Duration = Duration::from_secs(45);
/// Far more than the relay ever sends.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// What the person at the PC sees when the relay no longer understands this version.
pub const OUTDATED: &str = "the relay needs a newer Fuel Relay app";

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

#[derive(Debug)]
pub enum Command {
    /// Connects as this driver, dropping any earlier connection.
    Join(Join),
    Leave,
    Send(FromClient),
}

#[derive(Debug)]
pub enum Event {
    Message(ToClient),
    Failed(Failure),
}

#[derive(Debug, PartialEq)]
pub struct Failure {
    pub message: String,
    /// The relay refused us, so trying again soon would only use up requests.
    pub refused: bool,
}

pub struct Uploader {
    pub commands: Sender<Command>,
    pub events: Receiver<Event>,
}

impl Uploader {
    pub fn start(relay: Relay) -> Self {
        let (commands, inbox) = channel();
        let (outbox, events) = channel();
        thread::spawn(move || run(&relay, &inbox, &outbox));
        Self { commands, events }
    }
}

struct Connection {
    socket: Socket,
    last_heard: Instant,
    last_ping: Instant,
}

fn run(relay: &Relay, inbox: &Receiver<Command>, outbox: &Sender<Event>) {
    let mut connection: Option<Connection> = None;
    loop {
        let command = if connection.is_some() {
            match inbox.try_recv() {
                Ok(command) => Some(command),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => break,
            }
        } else {
            match inbox.recv() {
                Ok(command) => Some(command),
                Err(_) => break,
            }
        };
        let result = match command {
            Some(Command::Join(join)) => {
                close(connection.take());
                connect(relay, &join).map(|new| {
                    connection = Some(new);
                    None
                })
            }
            Some(Command::Leave) => {
                close(connection.take());
                Ok(None)
            }
            Some(Command::Send(message)) => match &mut connection {
                Some(connection) => connection.send(&message).map(|()| None),
                // It broke before the client knew. The client has been told by now.
                None => Ok(None),
            },
            None => match &mut connection {
                Some(connection) => connection.listen(),
                None => Ok(None),
            },
        };
        let event = match result {
            Ok(None) => continue,
            Ok(Some(message)) => Event::Message(message),
            Err(failure) => {
                connection = None;
                Event::Failed(failure)
            }
        };
        if outbox.send(event).is_err() {
            break;
        }
    }
    close(connection);
}

impl Connection {
    fn send(&mut self, message: &FromClient) -> Result<(), Failure> {
        let text = serde_json::to_string(message).map_err(failure)?;
        self.socket.send(Message::text(text)).map_err(failure)
    }

    fn listen(&mut self) -> Result<Option<ToClient>, Failure> {
        if self.last_heard.elapsed() > SILENT_FOR {
            return Err(failure("the relay stopped answering"));
        }
        if self.last_ping.elapsed() >= PING_EVERY {
            self.last_ping = Instant::now();
            let ping = Message::Ping(Default::default());
            self.socket.send(ping).map_err(failure)?;
        }
        let message = match self.socket.read() {
            Ok(message) => message,
            Err(Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(failure(error)),
        };
        self.last_heard = Instant::now();
        match message {
            Message::Text(text) => understand(&text).map(Some),
            Message::Close(Some(frame)) if u16::from(frame.code) == CLOSE_REPLACED => {
                // Coming straight back would only throw the other one out again.
                Err(Failure {
                    message: "this app connected again somewhere else".into(),
                    refused: true,
                })
            }
            Message::Close(_) => Err(failure("the relay closed the connection")),
            _ => Ok(None),
        }
    }
}

/// The link and the screen are built from what the relay says, so accept only what it should say.
fn understand(text: &str) -> Result<ToClient, Failure> {
    match serde_json::from_str(text) {
        Ok(ToClient::Joined { key }) if !is_key(&key) => {}
        Ok(message) => return Ok(message),
        Err(_) => {}
    }
    Err(failure(
        "the relay sent something this app doesn't understand",
    ))
}

/// Says goodbye, so the page shows it straight away.
fn close(connection: Option<Connection>) {
    if let Some(mut connection) = connection {
        let _ = connection.socket.close(None);
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            match connection.socket.read() {
                Err(Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => return,
                Ok(_) => {}
            }
        }
    }
}

fn connect(relay: &Relay, join: &Join) -> Result<Connection, Failure> {
    let scheme = if relay.tls { "wss" } else { "ws" };
    let url = format!("{scheme}://{}:{}{PUBLISH_PATH}", relay.host, relay.port);
    let mut request = url.into_client_request().map_err(failure)?;
    let protocols = format!("{SUBPROTOCOL}, {}", join.encode());
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        protocols.parse().map_err(failure)?,
    );
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_ANSWER_BYTES))
        .max_frame_size(Some(MAX_ANSWER_BYTES));
    match tungstenite::client_tls_with_config(request, open(relay)?, Some(config), None) {
        Ok((socket, _)) => {
            // Not through a cloned handle, because on Windows each handle has its own timeout.
            let stream = match socket.get_ref() {
                MaybeTlsStream::Plain(stream) => stream,
                MaybeTlsStream::NativeTls(stream) => stream.get_ref(),
                _ => return Err(failure("unknown connection type")),
            };
            stream.set_read_timeout(Some(LISTEN)).map_err(failure)?;
            Ok(Connection {
                socket,
                last_heard: Instant::now(),
                last_ping: Instant::now(),
            })
        }
        Err(HandshakeError::Failure(Error::Http(response))) => {
            let message = match response.status().as_u16() {
                400 => OUTDATED.into(),
                429 => "the relay is full or busy, trying again in 2 minutes".into(),
                status => format!("the relay answered with error {status}"),
            };
            Err(Failure {
                message,
                refused: true,
            })
        }
        Err(error) => Err(failure(error)),
    }
}

fn open(relay: &Relay) -> Result<TcpStream, Failure> {
    let mut last = failure("the relay's address wasn't found");
    let addresses = (relay.host.as_str(), relay.port)
        .to_socket_addrs()
        .map_err(failure)?;
    for address in addresses {
        match TcpStream::connect_timeout(&address, TIMEOUT) {
            Ok(stream) => {
                stream.set_read_timeout(Some(TIMEOUT)).map_err(failure)?;
                stream.set_write_timeout(Some(TIMEOUT)).map_err(failure)?;
                return Ok(stream);
            }
            Err(error) => last = failure(error),
        }
    }
    Err(last)
}

fn failure(error: impl ToString) -> Failure {
    Failure {
        message: error.to_string(),
        refused: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_proper_answers_are_understood() {
        let key = "0a".repeat(24);
        let joined = |key: &str| serde_json::to_string(&ToClient::Joined { key: key.into() });
        assert_eq!(
            understand(&joined(&key).unwrap()),
            Ok(ToClient::Joined { key })
        );
        assert_eq!(understand(r#"{"picked":true}"#), Ok(ToClient::Picked(true)));
        for bad in [
            joined("\u{1b}[2J\" --flag").unwrap(),
            joined("").unwrap(),
            "{\"\u{1b}[2J\":1}".into(),
        ] {
            let error = understand(&bad).unwrap_err();
            assert!(!error.message.contains('\u{1b}'));
        }
    }
}
