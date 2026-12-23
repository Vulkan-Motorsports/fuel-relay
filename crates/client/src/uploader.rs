//! The connection to the relay, on its own thread so a slow network never delays reading.

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

use fuel_relay_core::protocol::{Ack, PUBLISH_PATH, SUBPROTOCOL, Update};
use fuel_relay_core::publish::Reason;
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::HandshakeError;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error, Message, WebSocket};

use crate::link::Link;

const TIMEOUT: Duration = Duration::from_secs(10);
/// Pings keep the connection open between laps. Cloudflare answers them without counting them.
const PING_EVERY: Duration = Duration::from_secs(30);

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

#[derive(Debug)]
pub enum Event {
    Acked(Ack),
    Failed(Failure),
}

#[derive(Debug, PartialEq)]
pub struct Failure {
    pub message: String,
    /// The relay refused us, so trying again soon would only use up requests.
    pub refused: bool,
}

pub struct Uploader {
    pub updates: Sender<Update>,
    pub events: Receiver<Event>,
}

impl Uploader {
    /// Connects only when there is something to send.
    pub fn start(link: Link) -> Self {
        let (updates, inbox) = channel();
        let (outbox, events) = channel();
        thread::spawn(move || run(&link, &inbox, &outbox));
        Self { updates, events }
    }
}

/// Connects once to see whether the relay accepts this link.
pub fn check(link: &Link) -> Result<(), Failure> {
    let mut socket = connect(link)?;
    let _ = socket.close(None);
    while socket.read().is_ok() {}
    Ok(())
}

fn run(link: &Link, inbox: &Receiver<Update>, outbox: &Sender<Event>) {
    let mut connection: Option<Socket> = None;
    loop {
        let result = match inbox.recv_timeout(PING_EVERY) {
            Ok(update) => send(link, &mut connection, &update).map(Some),
            Err(RecvTimeoutError::Timeout) => match &mut connection {
                Some(socket) => ping(socket).map(|()| None),
                None => continue,
            },
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let event = match result {
            Ok(Some(ack)) => Event::Acked(ack),
            Ok(None) => continue,
            Err(failure) => {
                connection = None;
                Event::Failed(failure)
            }
        };
        if outbox.send(event).is_err() {
            return;
        }
    }
}

fn send(link: &Link, connection: &mut Option<Socket>, update: &Update) -> Result<Ack, Failure> {
    let socket = match connection {
        Some(socket) => socket,
        None => connection.insert(connect(link)?),
    };
    let text = serde_json::to_string(update).map_err(failure)?;
    socket.send(Message::text(text)).map_err(failure)?;
    let ack = loop {
        match socket.read().map_err(failure)? {
            Message::Text(text) => break serde_json::from_str(&text).map_err(failure)?,
            Message::Close(_) => return Err(failure("the relay closed the connection")),
            _ => {}
        }
    };
    // Out of the car: free this team's slot for the next driver.
    if update.reason == Reason::StoppedDriving
        && let Some(mut socket) = connection.take()
    {
        let _ = socket.close(None);
        while socket.read().is_ok() {}
    }
    Ok(ack)
}

fn ping(socket: &mut Socket) -> Result<(), Failure> {
    socket
        .send(Message::Ping(Default::default()))
        .map_err(failure)?;
    loop {
        match socket.read().map_err(failure)? {
            Message::Pong(_) => return Ok(()),
            Message::Close(_) => return Err(failure("the relay closed the connection")),
            _ => {}
        }
    }
}

fn connect(link: &Link) -> Result<Socket, Failure> {
    let scheme = if link.tls { "wss" } else { "ws" };
    let url = format!("{scheme}://{}:{}{PUBLISH_PATH}", link.host, link.port);
    let mut request = url.into_client_request().map_err(failure)?;
    let protocols = format!("{SUBPROTOCOL}, {}", link.key);
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        protocols.parse().map_err(failure)?,
    );
    match tungstenite::client_tls(request, open(link)?) {
        Ok((socket, _)) => Ok(socket),
        Err(HandshakeError::Failure(Error::Http(response))) => {
            let message = match response.status().as_u16() {
                401 => "the relay doesn't know this team link".into(),
                429 => "the relay is refusing connections for now".into(),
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

fn open(link: &Link) -> Result<TcpStream, Failure> {
    let mut last = failure("the relay's address wasn't found");
    let addresses = (link.host.as_str(), link.port)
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
