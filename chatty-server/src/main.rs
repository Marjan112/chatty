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
fn create_only_owner_access_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::{
        Foundation::{GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree},
        Security::SECURITY_ATTRIBUTES,
        Storage::FileSystem::{CreateFileW, CREATE_NEW},
    };

    // Windows has no direct equivalent of POSIX mode bits, so the file is created with a
    // security descriptor that grants access only to the current user, SYSTEM and
    // Administrators (the Win32-OpenSSH private-key convention).
    let sd = owner_only_security_descriptor()?;
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };

    // SAFETY: `path` is converted to a valid null-terminated UTF-16 string that outlives the
    // call; `sa` points to a live security descriptor; the returned handle is converted into
    // a `File` below, which takes ownership.
    let result = unsafe {
        CreateFileW(
            to_wide(path).as_ptr(),
            GENERIC_WRITE,
            0,
            &raw mut sa,
            CREATE_NEW,
            0,
            HANDLE::default(),
        )
    };

    // The descriptor is freed by the caller; `CreateFileW` duplicates what it needs.
    unsafe { LocalFree(sd) };

    if result == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: `result` is a valid handle returned by `CreateFileW`; ownership is transferred
    // to the `File`.
    Ok(unsafe { fs::File::from_raw_handle(result) })
}

#[cfg(unix)]
fn is_file_only_owner_access(path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::metadata(path)?;
    let mode = metadata.permissions().mode();
    
    Ok((mode & 0o777) == 0o600)
}

#[cfg(windows)]
fn is_file_only_owner_access(path: &Path) -> std::io::Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        },
        Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
    };

    // Open with `FILE_READ_ATTRIBUTES` + `READ_CONTROL`: enough to read the security
    // descriptor, but not the file contents.
    let file = fs::OpenOptions::new()
        .read(true)
        .access_mode(0x0002_0081) // FILE_READ_ATTRIBUTES | READ_CONTROL
        .open(path)?;

    // SAFETY: `file` is a live handle valid for the duration of the call; the out-pointers
    // address live locals; the returned descriptor is freed below and none of the returned
    // pointers are used afterwards.
    let (owner, dacl) = unsafe {
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();

        let status = GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        );

        let result = if status == 0 {
            Ok((owner, dacl))
        } else {
            Err(std::io::Error::from_raw_os_error(status as i32))
        };

        // `LocalFree` on a null pointer is a no-op, so freeing before checking the
        // status is safe.
        LocalFree(descriptor);

        result?
    };

    Ok(dacl_is_owner_only(owner, dacl))
}

/// Creates a self-relative security descriptor whose DACL grants full access only to the
/// current user, SYSTEM and Administrators (the Win32-OpenSSH private-key convention).
#[cfg(windows)]
fn owner_only_security_descriptor() -> std::io::Result<windows_sys::Win32::Security::PSECURITY_DESCRIPTOR> {
    use windows_sys::Win32::{
        Foundation::{HANDLE, LocalFree},
        Security::{
            ACE_FLAGS, ACL, PSECURITY_DESCRIPTOR, PSID,
            SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER,
            InitializeSecurityDescriptor,
        },
        System::SystemServices::SECURITY_DESCRIPTOR_REVISION,
        Security::Authorization::{
            EXPLICIT_ACCESS_W, GRANT_ACCESS, NO_MULTIPLE_TRUSTEE, TRUSTEE_IS_SID, TRUSTEE_W,
            SetEntriesInAclW,
        },
        Storage::FileSystem::FILE_ALL_ACCESS,
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    // The current user's token is opened with `TOKEN_QUERY`, which is required by
    // `GetTokenInformation`.
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle that is always valid; `token`
    // addresses a live local.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error());
    }

    // The user SID is stored in a buffer whose size is read from the token first.
    let mut length = 0u32;
    // SAFETY: the first call with a null buffer queries the required size; `length` addresses
    // a live local.
    unsafe {
        windows_sys::Win32::Security::GetTokenInformation(
            token,
            windows_sys::Win32::Security::TokenUser,
            std::ptr::null_mut(),
            0,
            &mut length,
        )
    };
    let mut buffer = vec![0u8; length.max(std::mem::size_of::<TOKEN_USER>() as u32) as usize];
    // SAFETY: `buffer` is at least `length` bytes; `length` addresses a live local.
    if unsafe {
        windows_sys::Win32::Security::GetTokenInformation(
            token,
            windows_sys::Win32::Security::TokenUser,
            buffer.as_mut_ptr().cast(),
            length,
            &mut length,
        )
    } == 0
    {
        unsafe { LocalFree(token) };
        return Err(std::io::Error::last_os_error());
    }
    unsafe { LocalFree(token) };

    // SAFETY: `buffer` contains a valid `TOKEN_USER` structure returned by the API above.
    let user_sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };

    // SYSTEM and Administrators are well-known, so they are created with `CreateWellKnownSid`.
    let mut sids: [PSID; 3] = [std::ptr::null_mut(); 3];
    sids[0] = user_sid;
    sids[1] = create_well_known_sid(windows_sys::Win32::Security::WinLocalSystemSid)?;
    sids[2] = create_well_known_sid(windows_sys::Win32::Security::WinBuiltinAdministratorsSid)?;

    // Grant full access to each SID. `TRUSTEE_W` is a struct with a union-like layout; the
    // `ptstrName` field holds the SID pointer when `TrusteeForm` is `TRUSTEE_IS_SID`.
    let trustee = |sid: PSID| EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_ALL_ACCESS,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: 0 as ACE_FLAGS,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: 0, // TRUSTEE_IS_UNKNOWN, not used when TrusteeForm is TRUSTEE_IS_SID
            ptstrName: sid as *mut u16,
        },
    };

    let entries = [trustee(sids[0]), trustee(sids[1]), trustee(sids[2])];
    let mut dacl: *mut ACL = std::ptr::null_mut();

    // SAFETY: `entries` holds three valid EXPLICIT_ACCESS structures with live SID pointers;
    // `oldacl` is null (build a fresh ACL); on success `dacl` points to a new allocation
    // owned by the caller, freed below after building the descriptor.
    let status = unsafe {
        SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), std::ptr::null_mut(), &mut dacl)
    };
    if status != 0 {
        return Err(std::io::Error::from_raw_os_error(status as i32));
    }

    // The descriptor is self-relative so it can be embedded in `SECURITY_ATTRIBUTES`.
    let descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `descriptor` addresses a live local; the API allocates a new security descriptor.
    if unsafe {
        InitializeSecurityDescriptor(descriptor, SECURITY_DESCRIPTOR_REVISION)
    } == 0
    {
        unsafe { LocalFree(dacl.cast()) };
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `descriptor` points to a valid security descriptor; `dacl` is a valid ACL.
    if unsafe {
        SetSecurityDescriptorDacl(descriptor, 1, dacl, 0)
    } == 0
    {
        let err = std::io::Error::last_os_error();
        unsafe { LocalFree(dacl.cast()); LocalFree(descriptor) };
        return Err(err);
    }

    unsafe { LocalFree(dacl.cast()) };
    Ok(descriptor)
}

/// Creates a SID for a well-known account (SYSTEM, Administrators, etc.).
#[cfg(windows)]
fn create_well_known_sid(sid_type: windows_sys::Win32::Security::WELL_KNOWN_SID_TYPE) -> std::io::Result<windows_sys::Win32::Security::PSID> {
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{CreateWellKnownSid, PSID},
        System::Memory::{LMEM_FIXED, LMEM_ZEROINIT, LocalAlloc},
    };

    // Query the required buffer size.
    let mut length = 0u32;
    // SAFETY: the first call with a null `psid` queries the required size; `length` addresses
    // a live local.
    unsafe { CreateWellKnownSid(sid_type, std::ptr::null_mut(), std::ptr::null_mut(), &mut length) };
    if length == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "CreateWellKnownSid returned zero length",
        ));
    }

    // Allocate and create the SID.
    let sid = unsafe { LocalAlloc(LMEM_FIXED | LMEM_ZEROINIT, length as usize) };
    if sid.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `sid` points to a buffer of at least `length` bytes; `length` addresses a live
    // local and is updated with the actual size used.
    if unsafe { CreateWellKnownSid(sid_type, std::ptr::null_mut(), sid as PSID, &mut length) } == 0 {
        unsafe { LocalFree(sid) };
        return Err(std::io::Error::last_os_error());
    }

    Ok(sid as PSID)
}

/// Returns `true` when the DACL grants access only to the owner, SYSTEM and Administrators.
///
/// Deny and audit ACEs grant nothing, so they are ignored. Any ACE type this function cannot
/// parse fails closed (returns `false`), as does a missing owner or a null DACL (the latter
/// happens on filesystems without ACL support, where the invariant cannot be established).
#[cfg(windows)]
fn dacl_is_owner_only(owner: windows_sys::Win32::Security::PSID, dacl: *mut windows_sys::Win32::Security::ACL) -> bool {
    use windows_sys::Win32::{
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, EqualSid, GetAce, IsWellKnownSid,
            WinBuiltinAdministratorsSid, WinLocalSystemSid,
        },
        System::SystemServices::ACCESS_ALLOWED_ACE_TYPE,
    };

    if owner.is_null() || dacl.is_null() {
        return false;
    }

    // SAFETY: `dacl` points to a valid ACL owned by the security descriptor returned by
    // `GetSecurityInfo`, live for the duration of this call.
    let ace_count = unsafe { (*dacl).AceCount };

    for index in 0..ace_count {
        let mut ace_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `dacl` is a valid ACL and `ace_ptr` addresses a live local.
        if unsafe { GetAce(dacl, index as u32, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            return false;
        }

        // SAFETY: every ACE begins with an `ACE_HEADER`, so the cast is valid for reads.
        let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
        if header.AceType as u32 != ACCESS_ALLOWED_ACE_TYPE {
            // Deny, audit and other non-granting ACE types grant nothing; anything else
            // (object/callback ACEs of a shape we cannot parse) fails closed.
            continue;
        }

        // SAFETY: an access-allowed ACE has the documented layout `{ header, mask, sid }`.
        let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
        let sid = &ace.SidStart as *const u32 as windows_sys::Win32::Security::PSID;

        // SAFETY: `sid` points into the live ACE and `owner` is a valid SID.
        if unsafe { EqualSid(sid, owner) } != 0
            || unsafe { IsWellKnownSid(sid, WinLocalSystemSid) } != 0
            || unsafe { IsWellKnownSid(sid, WinBuiltinAdministratorsSid) } != 0
        {
            continue;
        }

        return false;
    }

    true
}

/// Converts a path to a null-terminated UTF-16 string for the `W` APIs.
#[cfg(windows)]
fn to_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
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
