//! SFTP browsing (issue 1379): a server's folders opened in a tab, as `ftp://` ones are (ftp.rs). Locations are
//! `sftp://[user@]host[:port]/path` strings, and inside the app they travel as `PathBuf`s like FTP's, so the backslashes `Path::join`
//! adds are normalized here. `/~` at the start of the path is the user's home folder on the server.
//!
//! Signing in, in this order: the keys of the OpenSSH agent (Windows' own `ssh-agent` service), the keys in `~/.ssh` that have no
//! passphrase, then a password the user typed for this one connection ([`set_password`]). A password is never written anywhere, and
//! one in the address is ignored. The server's key is checked against `~/.ssh/known_hosts`: an unknown key stops the connection and
//! asks the user ([`Question::UnknownKey`], then [`trust`]); a changed one is refused.
//!
//! A connection stays open for the next listing of the same server, so a password is asked once per connection. Blocking: call off
//! the interface thread. Every wait has a limit, so a server that stops answering fails its own listing only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rf_core::{Entry, EntryKind};
use russh::MethodKind;
use russh::client::{self, AuthResult};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKey};
use russh_sftp::client::SftpSession;

/// How long connecting and signing in may take.
const CONNECT_FOR: Duration = Duration::from_secs(15);
/// How long one request to the server may take once connected.
const ASK_FOR_SECS: u64 = 20;
/// The key files tried from `~/.ssh`, in OpenSSH's order.
const KEY_FILES: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];
/// Windows' OpenSSH agent.
const AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpUrl {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    /// Always starts with '/', no trailing '/' except for the root.
    pub path: String,
}

pub fn is_sftp(p: &Path) -> bool {
    // byte-safe: never slice inside a multi-byte character (C:\Öğrenci)
    p.to_str()
        .is_some_and(|s| s.len() > 7 && s.as_bytes()[..7].eq_ignore_ascii_case(b"sftp://"))
}

impl SftpUrl {
    pub fn parse(s: &str) -> Option<SftpUrl> {
        let s = s.replace('\\', "/");
        let rest = s
            .get(..7)
            .filter(|p| p.eq_ignore_ascii_case("sftp://"))
            .map(|_| &s[7..])?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (user, hostport) = match authority.rfind('@') {
            // (a password in the address is left out: it would sit in the history and the tab's title)
            Some(i) => (
                authority[..i]
                    .split(':')
                    .next()
                    .filter(|u| !u.is_empty())
                    .map(str::to_string),
                &authority[i + 1..],
            ),
            None => (None, authority),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                (h, p.parse().ok()?)
            }
            _ => (hostport, 22),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return None;
        }
        let mut path = path.to_string();
        while path.contains("//") {
            path = path.replace("//", "/");
        }
        while path.len() > 1 && path.ends_with('/') {
            path.pop();
        }
        Some(SftpUrl {
            host: host.to_string(),
            port,
            user,
            path,
        })
    }

    /// The user signed in as: the address's, or the Windows user's name as OpenSSH takes it.
    pub fn user_name(&self) -> String {
        self.user
            .clone()
            .or_else(|| std::env::var("USERNAME").ok())
            .unwrap_or_default()
    }

    /// What one connection is kept and asked about under: `user@host:port`.
    pub fn target(&self) -> String {
        format!("{}@{}:{}", self.user_name(), self.host, self.port)
    }
}

/// What the user has to answer before a server can be listed. Carried in a listing's error text ([`Question::encode`]), the way an
/// archive's password question is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// The server's key is not in known_hosts: trust it ([`trust`]) or not. `fingerprint` is SHA-256, as `ssh` prints it.
    UnknownKey {
        target: String,
        algorithm: String,
        fingerprint: String,
    },
    /// No key was taken: a password for `target`, `wrong` when the one typed was refused. `keys`: one of the user's keys was
    /// offered and refused (without, the user has none the app could offer: what the question says is not the same).
    Password {
        target: String,
        wrong: bool,
        keys: bool,
    },
}

const MARK: &str = "\u{1}sftp:";

impl Question {
    pub fn encode(&self) -> String {
        match self {
            Question::UnknownKey {
                target,
                algorithm,
                fingerprint,
            } => format!("{MARK}key\n{target}\n{algorithm}\n{fingerprint}"),
            Question::Password {
                target,
                wrong,
                keys,
            } => format!("{MARK}pw{}{}\n{target}", u8::from(*wrong), u8::from(*keys)),
        }
    }

    /// The question a listing's error text carries, if it carries one.
    pub fn decode(error: &str) -> Option<Question> {
        let rest = error.strip_prefix(MARK)?;
        let mut lines = rest.split('\n');
        match lines.next()? {
            "key" => Some(Question::UnknownKey {
                target: lines.next()?.to_string(),
                algorithm: lines.next()?.to_string(),
                fingerprint: lines.next()?.to_string(),
            }),
            kind @ ("pw00" | "pw01" | "pw10" | "pw11") => Some(Question::Password {
                target: lines.next()?.to_string(),
                wrong: kind.as_bytes()[2] == b'1',
                keys: kind.as_bytes()[3] == b'1',
            }),
            _ => None,
        }
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("rf-sftp")
            .enable_all()
            .build()
            .expect("SFTP runtime")
    })
}

struct Conn {
    // (kept for as long as the session: dropping it closes the connection)
    _handle: client::Handle<Client>,
    sftp: SftpSession,
}

fn pool() -> &'static Mutex<HashMap<String, Arc<Conn>>> {
    static POOL: OnceLock<Mutex<HashMap<String, Arc<Conn>>>> = OnceLock::new();
    POOL.get_or_init(Default::default)
}

/// Passwords typed for one connection each, taken out by it ([`set_password`]).
fn passwords() -> &'static Mutex<HashMap<String, String>> {
    static PW: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    PW.get_or_init(Default::default)
}

/// A server's key the user was asked about: its host and port, as known_hosts names them, and the key.
type Pending = (String, u16, PublicKey);

/// Server keys the user was asked about, kept until they answer ([`trust`]).
fn unknown_keys() -> &'static Mutex<HashMap<String, Pending>> {
    static KEYS: OnceLock<Mutex<HashMap<String, Pending>>> = OnceLock::new();
    KEYS.get_or_init(Default::default)
}

/// The password the user typed for `target`, used by its next connection and then forgotten.
pub fn set_password(target: &str, password: String) {
    passwords()
        .lock()
        .unwrap()
        .insert(target.to_string(), password);
}

/// The user trusts the key `target` showed ([`Question::UnknownKey`]): it is added to known_hosts, as `ssh` does when answered yes.
/// `fingerprint` is the one the user was shown: another connection may have met a different key meanwhile, and only the key the
/// user saw is written.
pub fn trust(target: &str, fingerprint: &str) -> std::io::Result<()> {
    let gone = || std::io::Error::other(crate::tr::tr("the server's key is no longer known"));
    let (host, port, key) = {
        let mut pending = unknown_keys().lock().unwrap();
        if pending
            .get(target)
            .ok_or_else(gone)?
            .2
            .fingerprint(HashAlg::Sha256)
            .to_string()
            != fingerprint
        {
            return Err(gone());
        }
        pending.remove(target).ok_or_else(gone)?
    };
    russh::keys::known_hosts::learn_known_hosts_path(&host, port, &key, known_hosts()?)
        .map_err(std::io::Error::other)
}

fn ssh_dir() -> std::io::Result<PathBuf> {
    std::env::home_dir()
        .map(|h| h.join(".ssh"))
        .ok_or_else(|| std::io::Error::other("no home folder"))
}

fn known_hosts() -> std::io::Result<PathBuf> {
    Ok(ssh_dir()?.join("known_hosts"))
}

/// What the server's key turned out to be, read after a connection that stopped.
#[derive(Default)]
enum KeyCheck {
    #[default]
    NotYet,
    Known,
    Unknown(PublicKey),
    Changed,
    Unreadable(String),
}

struct Client {
    host: String,
    port: u16,
    seen: Arc<Mutex<KeyCheck>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = key.public_key();
        let check = match known_hosts() {
            Ok(path) => match russh::keys::known_hosts::check_known_hosts_path(
                &self.host, self.port, &key, &path,
            ) {
                Ok(true) => KeyCheck::Known,
                // a key of another type than the one on record: russh calls that no match, but the host is known, and someone
                // in the way would offer just that; it is refused like a changed key, not asked about
                Ok(false)
                    if russh::keys::known_hosts::known_host_keys_path(
                        &self.host, self.port, &path,
                    )
                    .is_ok_and(|k| !k.is_empty()) =>
                {
                    KeyCheck::Changed
                }
                Ok(false) => KeyCheck::Unknown(key),
                Err(russh::keys::Error::KeyChanged { .. }) => KeyCheck::Changed,
                Err(e) => KeyCheck::Unreadable(e.to_string()),
            },
            Err(e) => KeyCheck::Unreadable(e.to_string()),
        };
        let ok = matches!(check, KeyCheck::Known);
        *self.seen.lock().unwrap() = check;
        Ok(ok)
    }
}

fn fail(text: impl Into<String>) -> std::io::Error {
    std::io::Error::other(text.into())
}

fn asked(q: Question) -> std::io::Error {
    fail(q.encode())
}

async fn connect(u: &SftpUrl) -> std::io::Result<Conn> {
    let target = u.target();
    let seen = Arc::new(Mutex::new(KeyCheck::NotYet));
    let config = Arc::new(client::Config {
        inactivity_timeout: None,
        ..Default::default()
    });
    let handler = Client {
        host: u.host.clone(),
        port: u.port,
        seen: seen.clone(),
    };
    let connected = client::connect(config, (u.host.as_str(), u.port), handler).await;
    let check = std::mem::take(&mut *seen.lock().unwrap());
    let mut handle = match (connected, check) {
        (Ok(h), KeyCheck::Known) => h,
        (_, KeyCheck::Unknown(key)) => {
            let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
            let algorithm = key.algorithm().to_string();
            unknown_keys()
                .lock()
                .unwrap()
                .insert(target.clone(), (u.host.clone(), u.port, key));
            return Err(asked(Question::UnknownKey {
                target,
                algorithm,
                fingerprint,
            }));
        }
        (_, KeyCheck::Changed) => {
            return Err(fail(
                crate::tr::tr(
                    "The key of {host} differs from the one in known_hosts; not connected",
                )
                .replace("{host}", &u.host),
            ));
        }
        (_, KeyCheck::Unreadable(e)) => return Err(fail(format!("known_hosts: {e}"))),
        (Err(e), _) => return Err(fail(format!("{}: {e}", crate::tr::tr("SFTP connection")))),
        (Ok(_), KeyCheck::NotYet) => return Err(fail(crate::tr::tr("SFTP connection"))),
    };
    let user = u.user_name();
    let signed = sign_in(&mut handle, &user).await;
    if !signed.done {
        // A server that does not take a password (one that takes only keys) is not asked for one that cannot work: it says so
        // (a server with only keys allowed asked for a password, PR 1490)
        if !signed.password {
            let msg = if signed.keys {
                "{host} accepts only SSH keys, and none of yours was accepted"
            } else {
                "{host} accepts only SSH keys, and none was found in the SSH agent or in .ssh"
            };
            return Err(fail(crate::tr::tr(msg).replace("{host}", &u.host)));
        }
        // the password is taken out here: a refused one is not tried again
        let typed = passwords().lock().unwrap().remove(&target);
        match typed {
            Some(pw) => {
                let ok = handle
                    .authenticate_password(user.as_str(), pw)
                    .await
                    .map_err(|e| fail(e.to_string()))?
                    .success();
                if !ok {
                    return Err(asked(Question::Password {
                        target,
                        wrong: true,
                        keys: signed.keys,
                    }));
                }
            }
            None => {
                return Err(asked(Question::Password {
                    target,
                    wrong: false,
                    keys: signed.keys,
                }));
            }
        }
    }
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| fail(e.to_string()))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| fail(e.to_string()))?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| fail(e.to_string()))?;
    sftp.set_timeout(ASK_FOR_SECS);
    Ok(Conn {
        _handle: handle,
        sftp,
    })
}

/// How signing in with keys went: `done` when one was taken; else `keys` when one was offered at all, and `password` when the
/// server still lists a password among the ways in.
struct SignedIn {
    done: bool,
    keys: bool,
    password: bool,
}

impl SignedIn {
    /// Takes in one answer of the server: signed in, or the ways in it still allows.
    fn take(&mut self, r: AuthResult) {
        match r {
            AuthResult::Success => self.done = true,
            AuthResult::Failure {
                remaining_methods, ..
            } => self.password = remaining_methods.contains(&MethodKind::Password),
        }
    }
}

/// Signs in with a key: the agent's, then the files' without a passphrase.
async fn sign_in(handle: &mut client::Handle<Client>, user: &str) -> SignedIn {
    // (a password is assumed allowed until the server says otherwise: one that never answers with its list is still asked)
    let mut s = SignedIn {
        done: false,
        keys: false,
        password: true,
    };
    // "none" first: its refusal is the list of the ways in the server takes
    if let Ok(r) = handle.authenticate_none(user).await {
        s.take(r);
        if s.done {
            return s;
        }
    }
    let rsa_hash = handle
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .flatten();
    if let Ok(mut agent) =
        russh::keys::agent::client::AgentClient::connect_named_pipe(AGENT_PIPE).await
        && let Ok(ids) = agent.request_identities().await
    {
        for id in ids {
            let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = id else {
                continue;
            };
            s.keys = true;
            if let Ok(r) = handle
                .authenticate_publickey_with(user, key, rsa_hash, &mut agent)
                .await
            {
                s.take(r);
                if s.done {
                    return s;
                }
            }
        }
    }
    let Ok(dir) = ssh_dir() else { return s };
    for name in KEY_FILES {
        // (a key with a passphrase is left to the agent, which asks for it itself)
        let Ok(key) = russh::keys::load_secret_key(dir.join(name), None) else {
            continue;
        };
        s.keys = true;
        if let Ok(r) = handle
            .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash))
            .await
        {
            s.take(r);
            if s.done {
                return s;
            }
        }
    }
    s
}

/// The kept connection to `u`'s server, or a new one.
async fn conn(u: &SftpUrl) -> std::io::Result<Arc<Conn>> {
    let target = u.target();
    if let Some(c) = pool().lock().unwrap().get(&target).cloned() {
        return Ok(c);
    }
    let c = Arc::new(
        tokio::time::timeout(CONNECT_FOR, connect(u))
            .await
            .map_err(|_| fail(crate::tr::tr("zaman aşımı")))??,
    );
    pool().lock().unwrap().insert(target, c.clone());
    Ok(c)
}

/// What a server's refusal says, once: OpenSSH sends the status's own name as its message, which russh-sftp prints after the
/// name ("Permission denied: Permission denied", PR 1490).
fn says(e: &russh_sftp::client::error::Error) -> String {
    match e {
        russh_sftp::client::error::Error::Status(st) => {
            let code = st.status_code.to_string();
            let msg = st.error_message.trim();
            if msg.is_empty() || msg.eq_ignore_ascii_case(&code) {
                code
            } else {
                format!("{code}: {msg}")
            }
        }
        e => e.to_string(),
    }
}

/// `/~` and `/~/…` on the server's home folder.
async fn real_path(sftp: &SftpSession, path: &str) -> std::io::Result<String> {
    let Some(rest) = path
        .strip_prefix("/~")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    else {
        return Ok(path.to_string());
    };
    let home = sftp.canonicalize(".").await.map_err(|e| fail(says(&e)))?;
    Ok(format!("{}{rest}", home.trim_end_matches('/')))
}

async fn list_on(sftp: &SftpSession, path: &str) -> std::io::Result<Vec<Entry>> {
    let dir = real_path(sftp, path).await?;
    let read = sftp
        .read_dir(dir.as_str())
        .await
        .map_err(|e| fail(format!("{dir}: {}", says(&e))))?;
    let mut out = Vec::new();
    for e in read {
        let name = e.file_name();
        if !safe_name(&name) {
            continue;
        }
        let mut meta = e.metadata();
        if e.file_type().is_symlink() {
            // a link is listed as what it points to, a folder one opened like a folder; a broken one stays a file
            if let Ok(m) = sftp.metadata(join(&dir, &name)).await {
                meta = m;
            }
        }
        out.push(entry(
            &name,
            meta.is_dir(),
            meta.size.unwrap_or(0),
            meta.mtime,
        ));
    }
    Ok(out)
}

/// Whether a server's name can stand for one item of the folder. The app makes an item's location by joining its name to the
/// folder's, and on Windows a name holding `\`, `/` or a drive (`C:\Windows`) would not stay under the `sftp://` folder: it could
/// make a local path the read-only guards let through. A server may send any bytes, so such names are left out of the listing.
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
}

/// An entry as the folder view shows it; names starting with a dot are hidden, as Unix keeps them.
/// Whether a server's name can be a file's name on this PC as it is. Windows takes `CON`, `NUL`, `COM1`… (with any extension) for
/// devices, and drops a name's trailing dots and spaces, so `a.` would be written over `a`; such items are left out of a download.
pub fn local_name_ok(name: &str) -> bool {
    const DEVICES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let numbered = (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.len() == 4
        && stem[3..]
            .chars()
            .all(|c| c.is_ascii_digit() || "¹²³".contains(c));
    safe_name(name)
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
        && !DEVICES.contains(&stem.as_str())
        && !numbered
}

fn entry(name: &str, dir: bool, size: u64, mtime: Option<u32>) -> Entry {
    const HIDDEN: u32 = 0x2;
    const DIRECTORY: u32 = 0x10;
    let attrs = if dir { DIRECTORY } else { 0 } | if name.starts_with('.') { HIDDEN } else { 0 };
    let modified = mtime.map_or(0, |t| i64::from(t) * 1000);
    Entry::new(
        name,
        if dir { EntryKind::Dir } else { EntryKind::File },
        if dir { 0 } else { size },
        modified,
        0,
        attrs,
    )
}

/// `name` inside the remote directory `dir` (a path on the server).
fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Lists a remote directory. An error may carry a [`Question`] for the user.
pub fn list(url: &str) -> std::io::Result<Vec<Entry>> {
    let u = SftpUrl::parse(url).ok_or_else(|| fail(crate::tr::tr("invalid SFTP address")))?;
    runtime().block_on(async {
        let c = conn(&u).await?;
        match list_on(&c.sftp, &u.path).await {
            Ok(v) => Ok(v),
            Err(e) => {
                // a connection the server closed meanwhile is opened again once; a folder that cannot be read fails as it is
                if c._handle.is_closed() {
                    pool().lock().unwrap().remove(&u.target());
                    let c = conn(&u).await?;
                    return list_on(&c.sftp, &u.path).await;
                }
                Err(e)
            }
        }
    })
}

/// Runs `work` on `url`'s server with the server's path of `url` (`/~` resolved). A connection the server already closed is opened
/// again first; nothing that changes the server is tried twice, since a connection lost halfway may have done its part.
fn on_server<T>(
    url: &str,
    work: impl AsyncFn(&SftpSession, String) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let u = SftpUrl::parse(url).ok_or_else(|| fail(crate::tr::tr("invalid SFTP address")))?;
    runtime().block_on(async {
        let mut c = conn(&u).await?;
        if c._handle.is_closed() {
            pool().lock().unwrap().remove(&u.target());
            c = conn(&u).await?;
        }
        let path = real_path(&c.sftp, &u.path).await?;
        work(&c.sftp, path).await
    })
}

fn sftp_error(what: &'static str, path: &str, e: impl std::fmt::Display) -> std::io::Error {
    // (a server's refusal named twice, "Permission denied: Permission denied", is said once, as in `says`)
    let e = e.to_string();
    let e = match e.split_once(": ") {
        Some((name, msg)) if name.eq_ignore_ascii_case(msg.trim()) => name.to_string(),
        _ => e,
    };
    fail(format!("{}: {path}: {e}", crate::tr::tr(what)))
}

/// Deletes `url`: a file, or a folder with all it holds. A link is deleted itself, never what it points to, and only what the
/// listing said is a folder is emptied.
pub fn delete(url: &str, is_dir: bool) -> std::io::Result<()> {
    on_server(url, async |sftp, path| {
        delete_on(sftp, path, is_dir, 0).await
    })
}

async fn delete_on(
    sftp: &SftpSession,
    path: String,
    is_dir: bool,
    depth: u32,
) -> std::io::Result<()> {
    // The listing shows a link to a folder as the folder (it opens like one), so what the server says of the path itself decides:
    // a link is removed as a link, and only a real folder is emptied; emptying through a link would delete what it points to.
    let own = sftp
        .symlink_metadata(path.as_str())
        .await
        .map_err(|e| sftp_error("SFTP delete", &path, e))?;
    if !is_dir || own.is_symlink() || !own.is_dir() {
        return sftp
            .remove_file(path.as_str())
            .await
            .map_err(|e| sftp_error("SFTP delete", &path, e));
    }
    if depth > 64 {
        return Err(sftp_error("SFTP delete", &path, "folders too deep"));
    }
    let read = sftp
        .read_dir(path.as_str())
        .await
        .map_err(|e| sftp_error("SFTP delete", &path, e))?;
    for e in read {
        let name = e.file_name();
        // (a name that would not stay inside this folder is not followed; each item is asked about again before it goes, above)
        if !safe_name(&name) {
            continue;
        }
        let dir = e.file_type().is_dir();
        Box::pin(delete_on(sftp, join(&path, &name), dir, depth + 1)).await?;
    }
    sftp.remove_dir(path.as_str())
        .await
        .map_err(|e| sftp_error("SFTP delete", &path, e))
}

/// Renames `url` to `new_name` in the same folder.
pub fn rename(url: &str, new_name: &str) -> std::io::Result<()> {
    if !safe_name(new_name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            crate::tr::tr("invalid name"),
        ));
    }
    on_server(url, async |sftp, path| {
        let parent = path
            .rsplit_once('/')
            .map_or("/", |(p, _)| if p.is_empty() { "/" } else { p })
            .to_string();
        sftp.rename(path.as_str(), join(&parent, new_name))
            .await
            .map_err(|e| sftp_error("SFTP rename", &path, e))
    })
}

/// Whether `a` and `b` are on the same server, as the same user: a move between them can be done on the server.
pub fn same_server(a: &str, b: &str) -> bool {
    matches!((SftpUrl::parse(a), SftpUrl::parse(b)), (Some(a), Some(b)) if a.target() == b.target())
}

/// Moves the items `urls` into the folder `dir_url` on the same server, each by a rename on the server: nothing goes down to the
/// PC and back up (a move cut and pasted within a server was downloaded, uploaded and deleted, PR 1490 / issue 1379). Uses
/// `posix-rename@openssh.com` when the server lists it, the plain rename otherwise. A name already in the folder is never
/// replaced (posix-rename would replace it): that item is left where it was and reported, the others still move. A folder is
/// not moved into itself.
pub fn move_into(urls: &[String], dir_url: &str) -> std::io::Result<()> {
    let target = SftpUrl::parse(dir_url)
        .ok_or_else(|| fail(crate::tr::tr("invalid SFTP address")))?
        .target();
    let mut from = Vec::new();
    for url in urls {
        let u = SftpUrl::parse(url)
            .filter(|u| u.target() == target)
            .ok_or_else(|| fail(crate::tr::tr("invalid SFTP address")))?;
        from.push(u.path);
    }
    on_server(dir_url, async |sftp, dir| {
        let mut first_error = None;
        for path in &from {
            let path = real_path(sftp, path).await?;
            let name = path.rsplit('/').next().unwrap_or_default();
            if !safe_name(name) {
                continue;
            }
            let to = join(&dir, name);
            if to == path {
                continue;
            }
            let moved = async {
                if dir == path || dir.starts_with(&format!("{path}/")) {
                    return Err(sftp_error(
                        "SFTP move",
                        &path,
                        crate::tr::tr("a folder cannot go into itself"),
                    ));
                }
                if sftp.symlink_metadata(to.as_str()).await.is_ok() {
                    return Err(sftp_error(
                        "SFTP move",
                        &to,
                        crate::tr::tr("already exists"),
                    ));
                }
                if !sftp
                    .posix_rename(path.as_str(), to.as_str())
                    .await
                    .map_err(|e| sftp_error("SFTP move", &path, e))?
                {
                    sftp.rename(path.as_str(), to.as_str())
                        .await
                        .map_err(|e| sftp_error("SFTP move", &path, e))?;
                }
                Ok(())
            };
            if let Err(e) = moved.await {
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    })
}

/// Makes the folder `name` inside `dir_url`.
pub fn make_dir(dir_url: &str, name: &str) -> std::io::Result<()> {
    if !safe_name(name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            crate::tr::tr("invalid name"),
        ));
    }
    on_server(dir_url, async |sftp, path| {
        let made = join(&path, name);
        sftp.create_dir(made.as_str())
            .await
            .map_err(|e| sftp_error("SFTP new folder", &made, e))
    })
}

/// Makes the empty file `name` inside `dir_url`, only if nothing of that name is there: New > Text document picks its name from the
/// listing on screen, which may be older than the server (#1716: a file made there since was emptied). `AlreadyExists` when the
/// name is taken.
pub fn new_file(dir_url: &str, name: &str) -> std::io::Result<()> {
    use russh_sftp::protocol::OpenFlags;
    if !safe_name(name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            crate::tr::tr("invalid name"),
        ));
    }
    on_server(dir_url, async |sftp, path| {
        let made = join(&path, name);
        match sftp
            .open_with_flags(
                made.as_str(),
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            )
            .await
        {
            Ok(_) => Ok(()),
            // (SFTP 3 has no code of its own for "exists": a refused create of a name that is there is taken as that)
            Err(_) if sftp.symlink_metadata(made.as_str()).await.is_ok() => {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    sftp_error("SFTP new file", &made, "already exists").to_string(),
                ))
            }
            Err(e) => Err(sftp_error("SFTP new file", &made, e)),
        }
    })
}

/// Downloads the file `url` to `dest`.
pub fn download(url: &str, dest: &Path) -> std::io::Result<()> {
    on_server(url, async |sftp, path| {
        fetch(sftp, path, false, dest, 0, &mut Vec::new()).await
    })
}

/// Downloads `url` into the local folder `dest_dir` under its own name: a file, or a folder with all it holds. Returns what was made.
pub fn download_into(url: &str, is_dir: bool, dest_dir: &Path) -> std::io::Result<PathBuf> {
    download_checked(url, is_dir, dest_dir).map(|f| f.path)
}

/// What [`download_checked`] made, and the server paths inside it that did not come down (#1716).
pub struct Fetched {
    pub path: PathBuf,
    pub left_out: Vec<String>,
}

/// [`download_into`], saying which items inside a folder were left out: a name Windows cannot use as it is, a second name that
/// differs from one already written only in case (Windows takes them for one file, so the second would be written over the
/// first), and a link to a folder. A cut deletes on the server only what came down whole. An item whose own name cannot be used,
/// or that would land on an item already in `dest_dir`, is an error: it is not written under another name.
pub fn download_checked(url: &str, is_dir: bool, dest_dir: &Path) -> std::io::Result<Fetched> {
    let name = SftpUrl::parse(url)
        .and_then(|u| u.path.rsplit('/').next().map(str::to_string))
        .unwrap_or_default();
    if !local_name_ok(&name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            crate::tr::tr("{name}: this name cannot be used on Windows").replace("{name}", &name),
        ));
    }
    let local = dest_dir.join(&name);
    if local.symlink_metadata().is_ok() {
        return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, crate::tr::tr("{name}: an item of this name is already copied (Windows does not tell names apart by case)").replace("{name}", &name)));
    }
    let left_out = on_server(url, async |sftp, path| {
        let mut left_out = Vec::new();
        fetch(sftp, path, is_dir, &local, 0, &mut left_out)
            .await
            .map(|()| left_out)
    })?;
    Ok(Fetched {
        path: local,
        left_out,
    })
}

/// Whether the item `name` of a server's folder is written into the local copy: a name Windows can use as it is, and not one that
/// differs only in case from a name already written there (`taken`, which it joins).
fn comes_down(name: &str, taken: &mut std::collections::HashSet<String>) -> bool {
    local_name_ok(name) && taken.insert(name.to_lowercase())
}

async fn fetch(
    sftp: &SftpSession,
    path: String,
    is_dir: bool,
    local: &Path,
    depth: u32,
    left_out: &mut Vec<String>,
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    if !is_dir {
        let mut from = sftp
            .open(path.as_str())
            .await
            .map_err(|e| sftp_error("SFTP download", &path, e))?;
        // (inside a folder `create_new`: nothing is written over, so two names Windows takes for one cannot meet in one file; the
        // item itself may replace its own earlier copy, as an opened file does)
        let mut to = if depth == 0 {
            std::fs::File::create(local)?
        } else {
            std::fs::File::create_new(local)?
        };
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = from
                .read(&mut buf)
                .await
                .map_err(|e| sftp_error("SFTP download", &path, e))?;
            if n == 0 {
                return Ok(());
            }
            std::io::Write::write_all(&mut to, &buf[..n])?;
        }
    }
    if depth > 64 {
        return Err(sftp_error("SFTP download", &path, "folders too deep"));
    }
    std::fs::create_dir_all(local)?;
    let read = sftp
        .read_dir(path.as_str())
        .await
        .map_err(|e| sftp_error("SFTP download", &path, e))?;
    // (the names written in this folder, as Windows compares them)
    let mut taken = std::collections::HashSet::new();
    for e in read {
        let name = e.file_name();
        let inner = join(&path, &name);
        // (only names that stay inside `local` and mean the same file on this PC)
        if !comes_down(&name, &mut taken) {
            left_out.push(inner);
            continue;
        }
        let dir = if e.file_type().is_symlink() {
            // Inside a folder a link to a file is fetched as the file, and a link to a folder is not followed: links that point at
            // each other would make the copy grow without end, whatever the depth limit. The folder the user chose is fetched even
            // when it is a link.
            match sftp.metadata(inner.as_str()).await {
                Ok(m) if m.is_dir() => {
                    left_out.push(inner);
                    continue;
                }
                Ok(_) => false,
                Err(_) => {
                    left_out.push(inner);
                    continue;
                }
            }
        } else {
            e.file_type().is_dir()
        };
        Box::pin(fetch(
            sftp,
            inner,
            dir,
            &local.join(&name),
            depth + 1,
            left_out,
        ))
        .await?;
    }
    Ok(())
}

/// Uploads the local file `local` into the remote folder `dir_url`, over a file of that name already there.
pub fn upload(local: &Path, dir_url: &str) -> std::io::Result<()> {
    let name = local_name(local)?;
    on_server(dir_url, async |sftp, path| {
        put(sftp, local, join(&path, &name)).await
    })
}

/// Checks whether a remote entry exists at `url`.
pub fn exists(url: &str) -> std::io::Result<bool> {
    on_server(url, async |sftp, path| {
        match sftp.symlink_metadata(path.as_str()).await {
            Ok(_) => Ok(true),
            Err(russh_sftp::client::error::Error::Status(s))
                if s.status_code == russh_sftp::protocol::StatusCode::NoSuchFile =>
            {
                Ok(false)
            }
            Err(e) => Err(sftp_error("SFTP stat", &path, e)),
        }
    })
}

/// Checks whether a remote directory specifically exists at `url`.
pub fn dir_exists(url: &str) -> std::io::Result<bool> {
    on_server(url, async |sftp, path| {
        match sftp.symlink_metadata(path.as_str()).await {
            Ok(meta) => Ok(meta.is_dir()),
            Err(russh_sftp::client::error::Error::Status(s))
                if s.status_code == russh_sftp::protocol::StatusCode::NoSuchFile =>
            {
                Ok(false)
            }
            Err(e) => Err(sftp_error("SFTP stat", &path, e)),
        }
    })
}

/// Uploads an already-open local file handle to `remote_file_url` using genuine exclusive
/// staging (`OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE`, NEVER `TRUNCATE`)
/// and non-clobbering SFTP v3 `SSH_FXP_RENAME` publication. Cleans up the staging file on any
/// error, cancellation, local mutation, or target race, reporting cleanup errors honestly (A04).
pub fn upload_file_handle_hashed_with_cancel(
    file: &mut std::fs::File,
    remote_file_url: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> std::io::Result<([u8; 32], u64)> {
    use russh_sftp::protocol::OpenFlags;
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use tokio::io::AsyncWriteExt;

    let pre = crate::remote::local_handle_stamp(file)?;
    let f_ro: &std::fs::File = file;
    on_server(remote_file_url, async |sftp, path| {
        use std::io::Seek;
        let (parent, leaf) = match path.rsplit_once('/') {
            Some(("", n)) => ("/", n),
            Some((p, n)) => (p, n),
            None => ("/", path.as_str()),
        };
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let stage = join(
            parent,
            &format!(
                ".{leaf}.rfstage-{}-{ts:x}-{nonce:x}.part",
                std::process::id()
            ),
        );

        let mut reader = f_ro;
        reader.seek(std::io::SeekFrom::Start(0))?;
        let mut to = sftp
            .open_with_flags(
                stage.as_str(),
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            )
            .await
            .map_err(|e| sftp_error("SFTP exclusive stage", &stage, e))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut total = 0u64;
        let stream_res = async {
            loop {
                if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "SFTP upload cancelled",
                    ));
                }
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                total = total.saturating_add(n as u64);
                to.write_all(&buf[..n])
                    .await
                    .map_err(|e| sftp_error("SFTP upload", &stage, e))?;
            }
            to.shutdown()
                .await
                .map_err(|e| sftp_error("SFTP upload", &stage, e))?;
            Ok(())
        }
        .await;
        drop(to);

        let cleanup_err = async |primary: std::io::Error| -> std::io::Error {
            match sftp.remove_file(stage.as_str()).await {
                Ok(()) => primary,
                Err(ce) => std::io::Error::new(
                    primary.kind(),
                    format!(
                        "{primary} (additionally failed cleaning remote stage '{stage}': {ce})"
                    ),
                ),
            }
        };

        if let Err(e) = stream_res {
            return Err(cleanup_err(e).await);
        }
        let post = match crate::remote::local_handle_stamp(f_ro) {
            Ok(p) => p,
            Err(e) => return Err(cleanup_err(e).await),
        };
        if post != pre || total != pre.byte_len {
            return Err(cleanup_err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "local source file changed during SFTP upload",
            ))
            .await);
        }
        // Standard SFTP v3 SSH_FXP_RENAME: atomic and strictly non-clobbering by protocol spec.
        if let Err(e) = sftp.rename(stage.as_str(), path.as_str()).await {
            return Err(cleanup_err(sftp_error("SFTP publish", &path, e)).await);
        }
        Ok((hasher.finalize().into(), total))
    })
}

/// Uploads an already-open local file handle directly to `remote_file_url` with exclusive staging.
pub fn upload_file_handle_hashed(
    file: &mut std::fs::File,
    remote_file_url: &str,
) -> std::io::Result<([u8; 32], u64)> {
    upload_file_handle_hashed_with_cancel(file, remote_file_url, None)
}

/// Streams a remote SFTP file back to compute its SHA-256 digest (only when its size is at most
/// `max_bytes`). Returns `Ok(None)` when size exceeds `max_bytes`.
pub fn remote_file_sha256(url: &str, max_bytes: u64) -> std::io::Result<Option<[u8; 32]>> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;
    on_server(url, async |sftp, path| {
        let meta = sftp
            .metadata(path.as_str())
            .await
            .map_err(|e| sftp_error("SFTP stat", &path, e))?;
        if let Some(sz) = meta.size
            && sz > max_bytes
        {
            return Ok(None);
        }
        let mut from = sftp
            .open(path.as_str())
            .await
            .map_err(|e| sftp_error("SFTP verify", &path, e))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = from
                .read(&mut buf)
                .await
                .map_err(|e| sftp_error("SFTP verify", &path, e))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > max_bytes {
                return Ok(None);
            }
            hasher.update(&buf[..n]);
        }
        Ok(Some(hasher.finalize().into()))
    })
}

/// Uploads the local file or folder `local` into the remote folder `dir_url` (a folder with all it holds; one that is already
/// there is written into).
pub fn upload_tree(local: &Path, dir_url: &str) -> std::io::Result<()> {
    let name = local_name(local)?;
    on_server(dir_url, async |sftp, path| {
        put_tree(sftp, local, join(&path, &name), 0).await
    })
}

fn local_name(local: &Path) -> std::io::Result<String> {
    local
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                crate::tr::tr("dosya adı yok"),
            )
        })
}

async fn put_tree(
    sftp: &SftpSession,
    local: &Path,
    remote: String,
    depth: u32,
) -> std::io::Result<()> {
    if !local.is_dir() {
        return put(sftp, local, remote).await;
    }
    if depth > 64 {
        return Err(sftp_error("SFTP upload", &remote, "folders too deep"));
    }
    if let Err(e) = sftp.create_dir(remote.as_str()).await {
        // (already there: written into; anything else shows when its files fail)
        log::debug!("sftp mkdir {remote}: {e}");
    }
    for e in std::fs::read_dir(local)? {
        let p = e?.path();
        let name = local_name(&p)?;
        Box::pin(put_tree(sftp, &p, join(&remote, &name), depth + 1)).await?;
    }
    Ok(())
}

async fn put(sftp: &SftpSession, local: &Path, remote: String) -> std::io::Result<()> {
    use russh_sftp::protocol::OpenFlags;
    use tokio::io::AsyncWriteExt;
    let (parent, leaf) = match remote.rsplit_once('/') {
        Some(("", n)) => ("/", n),
        Some((p, n)) => (p, n),
        None => ("/", remote.as_str()),
    };
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stage = join(
        parent,
        &format!(".{leaf}.rfstage-{}-{nonce:x}.part", std::process::id()),
    );
    let mut from = std::fs::File::open(local)?;
    let mut to = sftp
        .open_with_flags(
            stage.as_str(),
            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
        )
        .await
        .map_err(|e| sftp_error("SFTP exclusive stage", &stage, e))?;
    let mut buf = vec![0u8; 256 * 1024];
    let stream_res = async {
        loop {
            let n = std::io::Read::read(&mut from, &mut buf)?;
            if n == 0 {
                break;
            }
            to.write_all(&buf[..n])
                .await
                .map_err(|e| sftp_error("SFTP upload", &stage, e))?;
        }
        to.shutdown()
            .await
            .map_err(|e| sftp_error("SFTP upload", &stage, e))
    }
    .await;
    drop(to);
    if let Err(e) = stream_res {
        let _ = sftp.remove_file(stage.as_str()).await;
        return Err(e);
    }
    if let Err(e) = sftp.rename(stage.as_str(), remote.as_str()).await {
        let _ = sftp.remove_file(stage.as_str()).await;
        return Err(sftp_error("SFTP publish", &remote, e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_windows_would_read_otherwise_is_not_downloaded_as_it_is() {
        for ok in [
            "readme.txt",
            ".profile",
            "console.log",
            "COM10",
            "nul-ish.txt",
            "a b",
        ] {
            assert!(local_name_ok(ok), "{ok}");
        }
        for bad in [
            "CON",
            "con.txt",
            "NUL",
            "aux.tar.gz",
            "COM1",
            "lpt9.log",
            "a.",
            "a ",
            "a?b",
            "a*",
            "x|y",
            "...",
        ] {
            assert!(!local_name_ok(bad), "{bad}");
        }
    }

    #[test]
    fn a_move_stays_on_its_server_and_user() {
        assert!(same_server("sftp://me@h:22/a/x", "sftp://me@h/b"));
        assert!(!same_server("sftp://me@h/a", "sftp://you@h/a"));
        assert!(!same_server("sftp://me@h/a", "sftp://me@h:2222/a"));
        assert!(!same_server("sftp://me@h/a", "ftp://me@h/a"));
        assert!(
            move_into(&["sftp://me@other/x".into()], "sftp://me@h/b").is_err(),
            "not moved across servers"
        );
    }

    #[test]
    fn a_name_that_would_leave_the_folder_is_left_out() {
        for ok in ["readme.txt", ".profile", "a b", "ünï"] {
            assert!(safe_name(ok), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            r"a\b",
            "C:",
            r"C:\Windows",
            "x\0y",
            "x\ny",
        ] {
            assert!(!safe_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn an_address_gives_its_server_user_and_path() {
        let u = SftpUrl::parse("sftp://me@example.com:2222/srv/www/").unwrap();
        assert_eq!(
            (u.host.as_str(), u.port, u.user.as_deref(), u.path.as_str()),
            ("example.com", 2222, Some("me"), "/srv/www")
        );
        let u = SftpUrl::parse(r"sftp://example.com\home\me\a b").unwrap();
        assert_eq!(
            (u.port, u.path.as_str(), u.user),
            (22, "/home/me/a b", None)
        );
        assert_eq!(SftpUrl::parse("SFTP://h").unwrap().path, "/");
        assert_eq!(SftpUrl::parse("sftp://h//a///b").unwrap().path, "/a/b");
        assert_eq!(SftpUrl::parse("sftp://[::1]:22/x").unwrap().host, "::1");
        assert!(SftpUrl::parse("sftp:///x").is_none());
        assert!(SftpUrl::parse("ftp://h/x").is_none());
    }

    #[test]
    fn a_password_in_the_address_is_left_out() {
        let u = SftpUrl::parse("sftp://me:secret@h/x").unwrap();
        assert_eq!(u.user.as_deref(), Some("me"));
        assert_eq!(u.target(), "me@h:22");
        assert!(!format!("{u:?}").contains("secret"));
    }

    #[test]
    fn only_an_sftp_address_is_one() {
        assert!(is_sftp(Path::new("sftp://h/x")));
        assert!(is_sftp(Path::new(r"SFTP://h\x")));
        assert!(!is_sftp(Path::new("ftp://h/x")));
        assert!(!is_sftp(Path::new(r"C:\Öğrenci")));
        assert!(!is_sftp(Path::new("sftp://")));
    }

    #[test]
    fn a_question_survives_the_error_text_it_travels_in() {
        let key = Question::UnknownKey {
            target: "me@h:22".into(),
            algorithm: "ssh-ed25519".into(),
            fingerprint: "SHA256:abc+/=".into(),
        };
        assert_eq!(Question::decode(&key.encode()), Some(key));
        for (wrong, keys) in [(false, false), (false, true), (true, false), (true, true)] {
            let pw = Question::Password {
                target: "me@h:2222".into(),
                wrong,
                keys,
            };
            assert_eq!(Question::decode(&pw.encode()), Some(pw));
        }
        assert_eq!(Question::decode("Permission denied"), None);
        assert_eq!(Question::decode(&format!("{MARK}what\nx")), None);
    }

    #[test]
    fn a_refusal_whose_message_is_its_name_says_it_once() {
        use russh_sftp::client::error::Error;
        use russh_sftp::protocol::{Status, StatusCode};
        let st = |m: &str| {
            Error::Status(Status {
                id: 1,
                status_code: StatusCode::PermissionDenied,
                error_message: m.into(),
                language_tag: "en".into(),
            })
        };
        assert_eq!(says(&st("Permission denied")), "Permission denied");
        assert_eq!(says(&st("")), "Permission denied");
        assert_eq!(
            says(&st("quota reached")),
            "Permission denied: quota reached"
        );
        assert_eq!(says(&Error::Timeout), "Timeout");
    }

    #[test]
    fn a_listed_entry_is_hidden_when_its_name_starts_with_a_dot() {
        let e = entry(".bashrc", false, 3771, Some(1_700_000_000));
        assert_eq!(
            (e.size, e.modified_ms, e.attrs & 0x2),
            (3771, 1_700_000_000_000, 0x2)
        );
        let d = entry("www", true, 4096, None);
        assert!(d.is_dir());
        assert_eq!(
            (d.size, d.attrs & 0x2),
            (0, 0),
            "a folder's own size is the server's block, not what it holds"
        );
    }

    #[test]
    fn a_folder_comes_down_without_names_windows_takes_for_one() {
        let mut taken = std::collections::HashSet::new();
        assert!(comes_down("File.txt", &mut taken));
        assert!(
            !comes_down("file.txt", &mut taken),
            "a name differing only in case is left out, not written over the first"
        );
        assert!(!comes_down("FILE.TXT", &mut taken));
        assert!(comes_down("other.txt", &mut taken));
        for bad in ["what?.txt", "CON", "trailing.", "aux.txt"] {
            assert!(!comes_down(bad, &mut taken), "{bad}");
        }
    }

    #[test]
    fn an_item_whose_own_name_cannot_come_down_is_an_error_not_another_name() {
        // (refused before any connection: the port is never asked)
        let dest = std::env::temp_dir().join(format!("rf-sftp-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);
        std::fs::create_dir_all(&dest).unwrap();
        for bad in ["CON", "aux.txt", "trailing."] {
            let e = download_checked(&format!("sftp://u@127.0.0.1:9/d/{bad}"), false, &dest)
                .err()
                .expect(bad);
            assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{bad}: {e}");
        }
        std::fs::write(dest.join("File.txt"), b"UPPER").unwrap();
        let e = download_checked("sftp://u@127.0.0.1:9/d/file.txt", false, &dest)
            .err()
            .expect("a name already there");
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists, "{e}");
        assert_eq!(
            std::fs::read(dest.join("File.txt")).unwrap(),
            b"UPPER",
            "the copy already there is not written over"
        );
        assert_eq!(
            std::fs::read_dir(&dest).unwrap().count(),
            1,
            "nothing is made under another name"
        );
        let _ = std::fs::remove_dir_all(&dest);
    }

    /// Needs a server: RF_SFTP_TEST=sftp://user@host/path, signed in with the agent or a key in ~/.ssh, its key in known_hosts.
    #[test]
    fn live_server() {
        let Ok(base) = std::env::var("RF_SFTP_TEST") else {
            return;
        };
        let entries = list(&base).expect("list");
        eprintln!(
            "{:?}",
            entries
                .iter()
                .map(|e| e.name.to_string())
                .collect::<Vec<_>>()
        );
        assert!(!entries.is_empty());
        // asked again, the kept connection answers
        let again = list(&base).expect("list again");
        assert_eq!(again.len(), entries.len());
    }

    /// The whole way in, against four local servers with known_hosts and keys of a home of their own (USERPROFILE set to a test
    /// folder): RF_SFTP_FLOW=1, user `tester`; 127.0.0.1:2222 takes the home's id_ed25519, :2223 only the password `pw-test`, :2224
    /// has a key of its own, :2225 takes only a key that is not the home's. Each server's key must be unknown at the start.
    #[test]
    fn live_way_in() {
        if std::env::var("RF_SFTP_FLOW").is_err() {
            return;
        }
        let question =
            |url: &str| Question::decode(&list(url).expect_err("a question").to_string());
        // an unknown server asks first, and is listed once trusted, signed in with the home's key
        let url = "sftp://tester@127.0.0.1:2222/";
        let Some(Question::UnknownKey {
            target,
            algorithm,
            fingerprint,
        }) = question(url)
        else {
            panic!("asked about the key")
        };
        assert_eq!(
            (target.as_str(), algorithm.as_str()),
            ("tester@127.0.0.1:2222", "ssh-ed25519")
        );
        assert!(fingerprint.starts_with("SHA256:"), "{fingerprint}");
        assert!(
            trust(&target, "SHA256:not-the-one-shown").is_err(),
            "only the key the user was shown is trusted"
        );
        trust(&target, &fingerprint).expect("trust");
        let names: Vec<String> = list(url)
            .expect("list")
            .iter()
            .map(|e| e.name.to_string())
            .collect();
        assert!(
            names.contains(&"readme.txt".to_string()) && names.contains(&"docs".to_string()),
            "{names:?}"
        );
        let inner = list("sftp://tester@127.0.0.1:2222/docs").expect("a folder inside");
        assert_eq!(
            inner
                .iter()
                .map(|e| (e.name.to_string(), e.size))
                .collect::<Vec<_>>(),
            vec![("data.bin".to_string(), 5000)]
        );
        // a server that takes no key asks for a password, again when the one typed is refused, and lists with the right one
        let url = "sftp://tester@127.0.0.1:2223/";
        let Some(Question::UnknownKey {
            target,
            fingerprint,
            ..
        }) = question(url)
        else {
            panic!("asked about the key")
        };
        trust(&target, &fingerprint).unwrap();
        assert_eq!(
            question(url),
            Some(Question::Password {
                target: target.clone(),
                wrong: false,
                keys: true
            })
        );
        set_password(&target, "nope".into());
        assert_eq!(
            question(url),
            Some(Question::Password {
                target: target.clone(),
                wrong: true,
                keys: true
            })
        );
        assert_eq!(
            question(url),
            Some(Question::Password {
                target: target.clone(),
                wrong: false,
                keys: true
            }),
            "a refused password is not kept"
        );
        set_password(&target, "pw-test".into());
        assert!(!list(url).expect("list with the password").is_empty());
        assert!(
            passwords().lock().unwrap().is_empty(),
            "the password is forgotten once used"
        );
        // a server that takes only keys, none of them the home's, says so and asks for no password (PR 1490)
        let url = "sftp://tester@127.0.0.1:2225/";
        let Some(Question::UnknownKey {
            target,
            fingerprint,
            ..
        }) = question(url)
        else {
            panic!("asked about the key")
        };
        trust(&target, &fingerprint).unwrap();
        let e = list(url).expect_err("refused").to_string();
        assert!(
            Question::decode(&e).is_none()
                && e.contains("accepts only SSH keys, and none of yours"),
            "{e}"
        );
        // a server whose key is not the one known_hosts has for it is refused, and asks nothing
        let path = known_hosts().unwrap();
        let (_, other) = russh::keys::known_hosts::known_host_keys_path("127.0.0.1", 2222, &path)
            .unwrap()
            .remove(0);
        russh::keys::known_hosts::learn_known_hosts_path("127.0.0.1", 2224, &other, &path).unwrap();
        let e = list("sftp://tester@127.0.0.1:2224/")
            .expect_err("refused")
            .to_string();
        assert!(
            Question::decode(&e).is_none() && e.contains("known_hosts"),
            "{e}"
        );
    }

    /// Against the test server where the home's key signs in, `RF_SFTP_RW` set: a folder made, files and a folder sent up and back, renamed, deleted.
    #[test]
    fn live_changes() {
        if std::env::var("RF_SFTP_RW").is_err() {
            return;
        }
        let base = "sftp://tester@127.0.0.1:2222/";
        let names = |url: &str| -> Vec<String> {
            list(url)
                .expect("list")
                .iter()
                .map(|e| e.name.to_string())
                .collect()
        };
        // (the server's key trusted first if no other test did)
        if let Err(e) = list(base)
            && let Some(Question::UnknownKey {
                target,
                fingerprint,
                ..
            }) = Question::decode(&e.to_string())
        {
            trust(&target, &fingerprint).expect("trust");
        }
        let _ = delete(&format!("{base}rw"), true);
        make_dir(base, "rw").expect("new folder");
        let rw = format!("{base}rw");
        let local = std::env::temp_dir().join(format!("rf-sftp-rw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&local);
        std::fs::create_dir_all(local.join("tree/inner")).unwrap();
        let body: Vec<u8> = (0..700_000u32).map(|i| (i * 7) as u8).collect();
        std::fs::write(local.join("big.bin"), &body).unwrap();
        std::fs::write(local.join("tree/inner/x.txt"), b"x").unwrap();
        upload(&local.join("big.bin"), &rw).expect("upload");
        upload_tree(&local.join("tree"), &rw).expect("upload a folder");
        assert_eq!(names(&rw).len(), 2);
        let back = local.join("back.bin");
        download(&format!("{rw}/big.bin"), &back).expect("download");
        assert_eq!(
            std::fs::read(&back).unwrap(),
            body,
            "the file comes back as it went"
        );
        let got = download_into(&format!("{rw}/tree"), true, &local.join("got"))
            .expect("download a folder");
        assert_eq!(std::fs::read(got.join("inner/x.txt")).unwrap(), b"x");
        // New > file: made only where the name is free, never over a file made since the listing (#1716)
        new_file(&rw, "new.txt").expect("a new file");
        upload(&local.join("tree/inner/x.txt"), &rw).expect("x.txt up");
        assert_eq!(
            new_file(&rw, "x.txt").expect_err("taken").kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            download(&format!("{rw}/x.txt"), &local.join("x-back.txt"))
                .map(|()| std::fs::read(local.join("x-back.txt")).unwrap())
                .unwrap(),
            b"x",
            "not emptied"
        );
        delete(&format!("{rw}/new.txt"), false).expect("delete new.txt");
        delete(&format!("{rw}/x.txt"), false).expect("delete x.txt");
        rename(&format!("{rw}/big.bin"), "renamed.bin").expect("rename");
        assert!(names(&rw).contains(&"renamed.bin".to_string()));
        assert!(
            rename(&format!("{rw}/renamed.bin"), r"..\out").is_err(),
            "a name that leaves the folder is refused"
        );
        // a move on the server: into a folder, never over a name already there, never a folder into itself
        move_into(&[format!("{rw}/renamed.bin")], &format!("{rw}/tree"))
            .expect("move on the server");
        assert!(
            names(&format!("{rw}/tree")).contains(&"renamed.bin".to_string())
                && !names(&rw).contains(&"renamed.bin".to_string())
        );
        upload(&local.join("big.bin"), &format!("{rw}/tree/inner")).expect("a second file");
        std::fs::write(local.join("renamed.bin"), b"other").unwrap();
        upload(&local.join("renamed.bin"), &rw).expect("same name above");
        assert!(
            move_into(&[format!("{rw}/renamed.bin")], &format!("{rw}/tree")).is_err(),
            "a name already there is not replaced"
        );
        assert_eq!(
            download(&format!("{rw}/tree/renamed.bin"), &local.join("kept.bin"))
                .map(|()| std::fs::read(local.join("kept.bin")).unwrap())
                .unwrap(),
            body
        );
        assert!(
            move_into(&[format!("{rw}/tree")], &format!("{rw}/tree/inner")).is_err(),
            "a folder does not go into itself"
        );
        // a link to a folder, listed as a folder, is deleted itself: what it points to stays (where the server can make links;
        // servers differ on the order of symlink's two paths, so whichever made a link to the folder counts)
        let link = |a: &'static str, b: &'static str| {
            on_server(&rw, async |sftp, path| {
                sftp.symlink(join(&path, a), join(&path, b))
                    .await
                    .map_err(|e| fail(e.to_string()))
            })
        };
        if link("link", "tree").is_ok() || link("tree", "link").is_ok() {
            let listed = list(&rw).expect("list");
            if listed.iter().any(|e| &*e.name == "link" && e.is_dir()) {
                delete(&format!("{rw}/link"), true).expect("delete a link");
                let tree = list(&format!("{rw}/tree")).expect("the folder is still there");
                assert!(
                    tree.iter().any(|e| &*e.name == "inner"),
                    "the folder a link pointed to keeps what it holds"
                );
            }
        }
        delete(&rw, true).expect("delete a folder with all it holds");
        assert!(!names(base).contains(&"rw".to_string()));
        let _ = std::fs::remove_dir_all(&local);
    }
}
