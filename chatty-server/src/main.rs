use std::{
    io::Write,
    fs, path::Path,
    net::{SocketAddr, IpAddr},
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher, DefaultHasher},
    sync::{Arc, atomic::{Ordering, AtomicU64}},
    time::{Duration, Instant}
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::{RwLock, Mutex, mpsc::{self, Sender}}
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject},
    ServerConfig
};
use tokio_rustls::TlsAcceptor;
use rcgen::generate_simple_self_signed;
use chrono::Local;
use clap::Parser;

use chatty_core::fingerprint::*;
use chatty_core::message::{Message, ClientRequest, ServerResponse, ServerEvent, ServerError, ServerWarning, send_message, receive_message};
use chatty_core::utils::{datetime_from_timestamp, validate_name, validate_color, MAX_MESSAGES, DEFAULT_COLORS};
use chatty_core::env::CHATTY_VERSION;

struct Client {
    addr: SocketAddr,
    name: String,
    color: String,
    outgoing_tx: Sender<(Option<i64>, Message)> 
}

impl Client {
    fn new(addr: SocketAddr, outgoing_tx: Sender<(Option<i64>, Message)>) -> Self {
        Self {
            addr,
            name: String::new(),
            color: "reset".into(),
            outgoing_tx
        }
    }
    
    fn set_random_color(&mut self) {
        let mut hasher = DefaultHasher::new();
        self.name.hash(&mut hasher);
        let hash = hasher.finish();

        let color_index = hash as usize % DEFAULT_COLORS.len();

        self.color = DEFAULT_COLORS[color_index].to_string();
    }
}

async fn init_handshake<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S) -> std::io::Result<()> {
    const EXPECTED_MAGIC: &[u8] = b"ChaTTY\0\0";
    let mut magic = [0u8; 8];

    stream.read_exact(&mut magic).await?;
    
    if magic != EXPECTED_MAGIC {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid client"));
    }

    stream.write_all(EXPECTED_MAGIC).await?;

    Ok(())
}

#[cfg(unix)]
fn create_only_owner_access_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(windows)]
fn create_only_owner_access_file(_path: &Path) -> std::io::Result<fs::File> {
    todo!("create_only_owner_access_file is not implemented for windows yet.") 
}

#[cfg(unix)]
fn is_file_only_owner_access(path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::metadata(path)?;
    let mode = metadata.permissions().mode();
    
    Ok((mode & 0o777) == 0o600)
}

#[cfg(windows)]
fn is_file_only_owner_access(_path: &Path) -> std::io::Result<bool> {
    todo!("is_file_only_owner_access is not implemented for windows yet.") 
}

struct ServerIdentity {
    certificate: CertificateDer<'static>,
    private_key: PrivateKeyDer<'static>,
    fingerprint: Fingerprint
}

impl ServerIdentity {
    fn load() -> std::io::Result<Self> {
        let home = std::env::home_dir()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "home directory not found"))?;

        let chatty_config = home.join(".chatty");
        fs::create_dir_all(&chatty_config)?;

        let cert_path = chatty_config.join("server.crt");
        let key_path = chatty_config.join("server.key");
        
        let (certificate, private_key) = if cert_path.exists() && key_path.exists() {
            match is_file_only_owner_access(&key_path) {
                Ok(false) => return Err(std::io::Error::other("Cannot load private key file because it is unprotected.")),
                // TODO: Error kind can be the same as `err`
                Err(err) => return Err(std::io::Error::other(format!("Cannot load private key file metadata: {err}"))),
                _ => {}
            }

            let certificate = CertificateDer::from_pem_file(cert_path)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;

            let private_key = PrivateKeyDer::from_pem_file(key_path)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;

            (certificate, private_key)
        } else {
            if let Err(err) = fs::remove_file(&cert_path) && err.kind() != std::io::ErrorKind::NotFound {
                return Err(std::io::Error::other(format!("Failed to remove obsolete {}: {}", cert_path.display(), err)));
            }

            if let Err(err) = fs::remove_file(&key_path) && err.kind() != std::io::ErrorKind::NotFound {
                return Err(std::io::Error::other(format!("Failed to remove obsolete {}: {}", key_path.display(), err)));
            }

            let cert = generate_simple_self_signed(Vec::new())
                .map_err(|err| std::io::Error::other(err.to_string()))?;

            let certificate = CertificateDer::from(cert.cert.der().to_vec());
            let private_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));

            let mut cert_file = fs::File::create_new(&cert_path)?;
            let mut key_file = create_only_owner_access_file(&key_path)?;

            cert_file.write_all(cert.cert.pem().as_bytes())?;
            key_file.write_all(cert.signing_key.serialize_pem().as_bytes())?;

            (certificate, private_key)
        };

        let fingerprint = Fingerprint::from_certificate(&certificate);

        Ok(Self {
            certificate,
            private_key,
            fingerprint
        })
    }
}

enum MessageCheckDecision {
    Allow,
    Reject,
    Ban
}

struct Tracker {
    last_disconnected_at: Option<Instant>,
    reconnect_trials: u8,
    timeout_at: Option<Instant>,
    last_message: Option<Instant>,
    message_spam_trials: u8
}

impl Tracker {
    fn new() -> Self {
        Tracker {
            last_disconnected_at: None,
            reconnect_trials: 3,
            timeout_at: None,
            last_message: None,
            message_spam_trials: 6
        }
    }
}

struct Server {
    clients: RwLock<HashMap<u64, Client>>,
    banned: RwLock<HashSet<IpAddr>>,
    events: Mutex<Vec<(i64, ServerEvent)>>,
    trackers: Mutex<HashMap<IpAddr, Tracker>>
}

impl Server {
    fn config() -> std::io::Result<TlsAcceptor> {
        let identity = ServerIdentity::load()?; 

        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![identity.certificate], identity.private_key)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("invalid TLS config: {err}")))?;

        println!("INFO: server fingerprint:");
        println!("{}", identity.fingerprint);

        Ok(TlsAcceptor::from(Arc::new(config)))
    }

    fn new() -> Self {
        Self {
            clients: RwLock::default(),
            banned: RwLock::default(),
            events: Mutex::default(),
            trackers: Mutex::default()
        }
    }

    async fn get_events(&self) -> Vec<(i64, ServerEvent)> {
        self.events.lock().await.clone()
    }

    async fn add_event(&self, timestamp: i64, event: ServerEvent) {
        let mut events = self.events.lock().await;
        events.push((timestamp, event));

        let messages_len = events.len();

        if messages_len > MAX_MESSAGES {
            events.drain(..messages_len - MAX_MESSAGES);
        }
    }

    async fn client_disconnect<S: std::fmt::Display + AsRef<str>>(&self, client_id: &u64, reason: S) {
        let client = {
            let mut clients = self.clients.write().await;
            match clients.remove(client_id) {
                Some(client) => client,
                None => return
            }
        };

        if client.name.is_empty() {
            println!("INFO: disconnected unauthenticated client {} | {}", client.addr, reason);
            return;
        }

        let timestamp = Local::now().timestamp();

        println!("INFO: `{}` disconnected at {} | {}", client.name, datetime_from_timestamp(timestamp), reason);

        let event = ServerEvent::ClientLeft {
            name: client.name,
            color: client.color,
            reason: reason.to_string()
        };

        self.broadcast(Some(timestamp), event).await;

        if let Some(tracker) = self.trackers.lock().await.get_mut(&client.addr.ip()) {
            tracker.last_disconnected_at = Some(Instant::now());
        }
    }

    async fn client_connected(&self, client_id: &u64, client_name: String) {
        let (kick_reason, tx, color) = {
            let mut clients = self.clients.write().await;

            if !clients.values().any(|c| c.name == client_name) {
                let Some(client) = clients.get_mut(client_id) else { return };
                let tx = client.outgoing_tx.clone();

                match validate_name(&client_name) {
                    Ok(client_name) => {
                        client.name = client_name;
                        client.set_random_color();
                        (None, tx, client.color.clone())
                    }
                    Err(err) => (Some(err.to_string()), tx, String::new())
                }
            } else {
                let Some(client) = clients.get(client_id) else { return };
                (Some("name was already taken".to_string()), client.outgoing_tx.clone(), String::new())
            }
        };

        if let Some(reason) = kick_reason {
            let response = ServerResponse::Kicked(reason);
            let _ = tx.send((None, Message::ServerResponse(response))).await;
            return;
        }

        let timestamp = Local::now().timestamp();

        println!("INFO: `{}` connected at {}", client_name, datetime_from_timestamp(timestamp));
        
        let response = ServerResponse::JoinAccepted { color: color.clone() };
        let _ = tx.send((None, Message::ServerResponse(response))).await;

        let events = self.get_events().await;

        for (timestamp, event) in events {
            if tx.send((Some(timestamp), Message::ServerEvent(event))).await.is_err() {
                return;
            }
        }

        let event = ServerEvent::ClientJoined {
            name: client_name,
            color 
        };
        self.broadcast(Some(timestamp), event).await;
    }

    async fn client_broadcast(&self, client_id: &u64, text: String) {
        let (txs, event, client_name) = {
            let clients = self.clients.read().await; 

            let client = match clients.get(client_id) {
                Some(client) => client,
                None => return
            };

            let txs = clients
                .values()
                .map(|c| c.outgoing_tx.clone())
                .collect::<Vec<_>>();

            let event = ServerEvent::MessageBroadcast {
                name: client.name.clone(),
                color: client.color.clone(),
                text: text.clone()
            };

            (txs, event, client.name.clone())
        };

        let timestamp_secs = Local::now().timestamp();

        println!("INFO: ({}) `{}` says: {}", datetime_from_timestamp(timestamp_secs), client_name, text);

        for tx in txs {
            let _ = tx.send((Some(timestamp_secs), Message::ServerEvent(event.clone()))).await;
        }

        self.add_event(timestamp_secs, event).await;
    }

    async fn send_client_list(&self, client_id: &u64) {
        let (tx, clients) = {
            let clients = self.clients.read().await;
            let client = match clients.get(client_id) {
                Some(client) => client,
                None => return
            };
            let clients = clients
                .values()
                .filter(|c| !c.name.is_empty())
                .map(|c| (c.name.clone(), c.color.clone()))
                .collect();
            (client.outgoing_tx.clone(), clients)
        };

        let _ = tx.send((None, Message::ServerResponse(ServerResponse::ClientList(clients)))).await;
    }

    async fn client_change_name(&self, client_id: &u64, new_name: String) {
        let (tx, result) = {
            let mut clients = self.clients.write().await;

            let name_taken = clients
                .values()
                .any(|client| client.name == new_name);

            let Some(client) = clients.get_mut(client_id) else { return };
            let tx = client.outgoing_tx.clone();

            if !name_taken {
                match validate_name(&new_name) {
                    Ok(new) => {
                        let old = std::mem::replace(&mut client.name, new.clone());
                        (tx, Ok((ServerResponse::NameChanged(new.clone()), ServerEvent::ClientNameChanged { old, new })))
                    }
                    Err(err) => (client.outgoing_tx.clone(), Err(ServerError::InvalidName(err)))
                }
            } else {
                (client.outgoing_tx.clone(), Err(ServerError::NameAlreadyTaken))
            }
        };

        match result {
            Ok((response, event)) => {
                let _ = tx.send((None, Message::ServerResponse(response))).await;
                self.broadcast(None, event).await;
            }
            Err(server_error) => {
                let response = ServerResponse::Error(server_error);
                let _ = tx.send((None, Message::ServerResponse(response))).await;
            }
        }
    }

    async fn client_change_color(&self, client_id: &u64, new_color: String) {
        let (tx, response) = {
            let mut clients = self.clients.write().await;
            let Some(client) = clients.get_mut(client_id) else { return };

            let tx = client.outgoing_tx.clone();

            match validate_color(&new_color) {
                Ok(new) => {
                    client.color = new.clone();
                    (tx, ServerResponse::ColorChanged(new))
                }
                Err(err) => (tx, ServerResponse::Error(ServerError::InvalidColor(err)))
            }
        };

        let _ = tx.send((None, Message::ServerResponse(response))).await;
    }

    async fn client_message_check(&self, client_id: &u64) -> MessageCheckDecision {
        let (tx, response, ban_ip) = { 
            let mut clients = self.clients.write().await;

            let client = match clients.get_mut(client_id) {
                Some(client) => client,
                None => return MessageCheckDecision::Reject
            };

            let mut trackers = self.trackers.lock().await;
            
            let tracker = match trackers.get_mut(&client.addr.ip()) {
                Some(tracker) => tracker,
                None => return MessageCheckDecision::Reject
            };

            let now = Instant::now();
            if let Some(last_message) = &mut tracker.last_message {
                if now.duration_since(*last_message) >= Duration::from_millis(250) {
                    *last_message = now;
                    return MessageCheckDecision::Allow;
                }
            } else {
                tracker.last_message = Some(now);
                return MessageCheckDecision::Allow;
            }

            tracker.message_spam_trials = tracker.message_spam_trials.saturating_sub(1);

            let (response, ban_ip) = match tracker.message_spam_trials {
                0 => (ServerResponse::Banned("spamming".to_string()), Some(client.addr.ip())),
                chances_left => (ServerResponse::Warning(ServerWarning::Spam { chances_left }), None)
            };

            (client.outgoing_tx.clone(), response, ban_ip)
        };

        let _ = tx.send((None, Message::ServerResponse(response))).await;

        if let Some(ip) = ban_ip {
            self.banned.write().await.insert(ip);
            return MessageCheckDecision::Ban;
        }

        MessageCheckDecision::Reject
    }

    async fn broadcast(&self, timestamp: Option<i64>, event: ServerEvent) {
        let timestamp = timestamp.unwrap_or_else(|| Local::now().timestamp());

        let txs: Vec<_> = {
            let clients = self.clients.read().await;
            clients
                .values()
                .map(|c| c.outgoing_tx.clone())
                .collect()
        };

        self.add_event(timestamp, event.clone()).await;

        for tx in txs {
            let _ = tx.send((Some(timestamp), Message::ServerEvent(event.clone()))).await;
        }
    }
}

async fn handle_client<S>(server: Arc<Server>, client_id: u64, mut stream: S, addr: SocketAddr) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static
{
    init_handshake(&mut stream).await?;

    let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<(Option<i64>, Message)>(MAX_MESSAGES);

    server.clients
        .write()
        .await
        .insert(client_id, Client::new(addr, outgoing_tx));

    server.trackers
        .lock()
        .await
        .entry(addr.ip())
        .or_insert_with(Tracker::new);

    let (mut reader, mut writer) = tokio::io::split(stream);

    let server_reader = server.clone();
    let reader_task = tokio::spawn(async move {
        loop {
            match receive_message(&mut reader).await {
                Ok((_timestamp, Message::ClientRequest(request))) => match request {
                    ClientRequest::Join(name) => server_reader.client_connected(&client_id, name).await,
                    ClientRequest::SendMessage(text) => match server_reader.client_message_check(&client_id).await {
                        MessageCheckDecision::Allow => server_reader.client_broadcast(&client_id, text).await,
                        MessageCheckDecision::Reject => {},
                        MessageCheckDecision::Ban => break
                    }
                    ClientRequest::GetClientList => server_reader.send_client_list(&client_id).await,
                    ClientRequest::ChangeName(new_name) => server_reader.client_change_name(&client_id, new_name).await,
                    ClientRequest::ChangeColor(new_color) => server_reader.client_change_color(&client_id, new_color).await
                }
                Ok(..) => { /* Ayo that's sus */ }
                Err(err) if matches!(err.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset) => {
                    server_reader.client_disconnect(&client_id, "connection closed").await;
                    break;
                }
                Err(err) => {
                    server_reader.client_disconnect(&client_id, err.to_string()).await;
                    break;
                }
            }    
        }
    });
    
    let server_writer = server.clone();
    let writer_task = tokio::spawn(async move {
        while let Some((timestamp, message)) = outgoing_rx.recv().await {
            if let Err(err) = send_message(&mut writer, &message, timestamp).await {
                let reason = match err.kind() {
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe => String::from("connection closed"),
                    _ => err.to_string()
                };
                server_writer.client_disconnect(&client_id, reason).await;
                break;
            }
            match message {
                Message::ServerResponse(ServerResponse::Kicked(reason)) => {
                    server_writer.client_disconnect(&client_id, format!("kicked: {reason}")).await;
                    break;
                }
                Message::ServerResponse(ServerResponse::Banned(reason)) => {
                    server_writer.client_disconnect(&client_id, format!("banned: {reason}")).await;
                    break;
                }
                _ => {}
            }
        }
        let _ = writer.shutdown().await;
    });

    let _ = tokio::join!(reader_task, writer_task); 

    if let Some(tracker) = server.trackers.lock().await.get_mut(&addr.ip()) {
        tracker.last_disconnected_at = Some(Instant::now());
    }

    Ok(())
}

#[derive(Parser)]
#[command(version = CHATTY_VERSION)]
struct Args {
    /// The port that the server will bind to
    #[arg(long, default_value_t = 0)]
    port: u16
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let args = Args::parse();

    println!("INFO: ChaTTY server {CHATTY_VERSION}");

    let listener = TcpListener::bind(format!("0.0.0.0:{}", args.port))
        .await
        .inspect_err(|err| eprintln!("ERROR: failed to bind: {err}"))?; 
    let tls_acceptor = Server::config()
        .inspect_err(|err| eprintln!("ERROR: TLS config failed: {err}"))?;

    println!("INFO: listening on port {}...", listener.local_addr()?.port());

    let server = Arc::new(Server::new());
    let client_id = Arc::new(AtomicU64::new(0));

    loop {
        if let Ok((stream, addr)) = listener.accept().await {
            let server = server.clone();
            let tls_acceptor = tls_acceptor.clone();
            let client_id = client_id.clone();

            tokio::spawn(async move {
                {
                    let banned = server.banned.read().await;

                    if banned.contains(&addr.ip()) {
                        return Err(std::io::ErrorKind::ConnectionRefused.into());
                    }
                }

                {
                    let mut trackers = server.trackers.lock().await;

                    if let Some(tracker) = trackers.get_mut(&addr.ip()) {
                        if let Some(timeout) = tracker.timeout_at {
                            if Instant::now().duration_since(timeout) < Duration::from_mins(2) {
                                return Err(std::io::ErrorKind::ConnectionRefused.into());
                            }

                            tracker.timeout_at = None;
                            tracker.reconnect_trials = 3;
                        }

                        if tracker.last_disconnected_at.is_some_and(|ld| Instant::now().duration_since(ld) < Duration::from_millis(250)) {
                            tracker.reconnect_trials = tracker.reconnect_trials.saturating_sub(1);

                            if tracker.reconnect_trials == 0 {
                                tracker.timeout_at = Some(Instant::now());
                            }

                            return Err(std::io::ErrorKind::ConnectionRefused.into());
                        }
                    }
                }

                let client_id = client_id.fetch_add(1, Ordering::Relaxed);

                let tls_stream = tokio::time::timeout(Duration::from_secs(5), tls_acceptor.accept(stream)).await??;
                handle_client(server, client_id, tls_stream, addr).await
            });
        }
    }
}
