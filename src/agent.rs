//! Access for an agent on this computer (MCP).
//!
//! A loopback server with a new token on every start. It reads the archive of
//! the accounts whose owner turned access on, refuses while ZapFast is locked,
//! and never shows locked chats. Anything others can see is handed to the app
//! as a [`Job`] and waits for the owner to allow it in ZapFast's window.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::archive::Archive;
use crate::model::{ChatKind, Content, Message};

/// Where the running copy leaves its port and token.
pub const ENDPOINT: &str = "agent.json";
const MAX_REQUEST: u64 = 32 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long the owner has to answer the confirmation window.
pub const CONFIRM_TIME: Duration = Duration::from_secs(120);
/// The longest message an agent may write, in characters.
const MAX_TEXT: usize = 4000;
/// Sends and reactions accepted in any minute.
const PER_MINUTE: usize = 5;
/// How long a download may take before the agent is told to ask again.
const DOWNLOAD_TIME: Duration = Duration::from_secs(60);
/// The largest file an agent may send.
const MAX_FILE: u64 = 100 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct AccountInfo {
    pub id: String,
    pub label: String,
    pub archive: PathBuf,
    pub enabled: bool,
    pub connected: bool,
}

#[derive(Clone, Debug)]
pub struct State {
    pub locked: bool,
    pub accounts: Vec<AccountInfo>,
}

/// Everything is refused until the app publishes its state.
impl Default for State {
    fn default() -> Self {
        Self {
            locked: true,
            accounts: Vec::new(),
        }
    }
}

/// What the server and the app's window share.
#[derive(Default)]
pub struct Hub {
    state: Mutex<State>,
    jobs: Mutex<VecDeque<Job>>,
    recent: Mutex<Vec<Instant>>,
    /// Set while one confirmation waits, so there is never a second.
    asking: AtomicBool,
}

pub type Shared = Arc<Hub>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl Hub {
    pub fn publish(&self, state: State) {
        *lock(&self.state) = state;
    }

    pub fn next_job(&self) -> Option<Job> {
        lock(&self.jobs).pop_front()
    }

    /// Counts one send, unless the last minute already has its share.
    fn count_send(&self, now: Instant) -> bool {
        let mut recent = lock(&self.recent);
        recent.retain(|at| now.duration_since(*at) < Duration::from_secs(60));
        let room = recent.len() < PER_MINUTE;
        if room {
            recent.push(now);
        }
        room
    }
}

/// What an agent asks the app to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Leave text in the composer. Nothing is sent, so nothing is asked.
    Draft { text: String },
    Send {
        text: String,
        /// The message replied to: its id and what it says.
        reply_to: Option<(String, String)>,
    },
    /// An empty emoji takes the reaction back.
    React {
        message: String,
        quoted: String,
        emoji: String,
    },
    SendFile {
        /// Resolved, so the confirmation names the file that is really read.
        path: PathBuf,
        size: u64,
        caption: String,
        /// Send the original bytes instead of a picture or video message.
        document: bool,
    },
    /// Fetch a received attachment to this computer. Nobody else sees it.
    Download { message: String },
}

impl Change {
    /// Whether the owner must allow it first.
    pub fn asks(&self) -> bool {
        !matches!(self, Self::Draft { .. } | Self::Download { .. })
    }
}

#[derive(Debug)]
pub struct Job {
    pub account: String,
    pub account_label: String,
    pub chat: String,
    pub chat_name: String,
    pub change: Change,
    /// After this the request has been answered and must not run.
    pub deadline: Instant,
    pub reply: Sender<Result<String, String>>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ChatRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub last_activity: i64,
    pub unread: u32,
    pub archived: bool,
    #[serde(skip)]
    pub locked: bool,
    /// Whether messages can be posted there.
    pub writable: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct MessageRow {
    pub chat: String,
    pub id: String,
    pub sender: String,
    pub from_me: bool,
    pub timestamp: i64,
    pub text: String,
}

/// A received message's file, and where it is once downloaded.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Attachment {
    pub mime: String,
    pub size: u64,
    pub path: Option<PathBuf>,
}

pub trait Source {
    fn attachment(&self, chat: &str, id: &str) -> Result<Option<Attachment>, String>;
    fn chats(&self) -> Result<Vec<ChatRow>, String>;
    fn messages(&self, chat: &str, limit: usize) -> Result<Vec<MessageRow>, String>;
    fn search(&self, query: &str, limit: usize) -> Result<Vec<MessageRow>, String>;
    fn message(&self, chat: &str, id: &str) -> Result<Option<MessageRow>, String>;
}

pub type Open<'a> = dyn Fn(&Path) -> Result<Box<dyn Source>, String> + 'a;

fn limit(request: &Value, default: usize, max: usize) -> usize {
    request["limit"]
        .as_u64()
        .map_or(default, |n| (n as usize).clamp(1, max))
}

fn text<'a>(request: &'a Value, key: &str) -> Result<&'a str, String> {
    request[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Falta '{key}'"))
}

const NOT_AVAILABLE: &str =
    "Cuenta no disponible. Actívala en ZapFast, en Ajustes: 'Let AI agents read this account'";

fn is_change(op: &str) -> bool {
    matches!(op, "draft_message" | "send_message" | "send_file" | "react")
}

/// Checks a request that changes something and names what would happen.
fn prepare(
    state: &State,
    request: &Value,
    open: &Open,
) -> Result<(AccountInfo, ChatRow, Change), String> {
    if state.locked {
        return Err("ZapFast está bloqueado".into());
    }
    let op = text(request, "op")?;
    let id = text(request, "account")?;
    let account = state
        .accounts
        .iter()
        .find(|a| a.enabled && a.id == id)
        .ok_or(NOT_AVAILABLE)?;
    let source = open(&account.archive)?;
    let chat_id = text(request, "chat")?;
    let chat = source
        .chats()?
        .into_iter()
        .find(|c| c.id == chat_id && !c.locked)
        .ok_or("Chat no disponible")?;
    if !chat.writable {
        return Err("En ese chat no se puede escribir".into());
    }
    let written = || -> Result<String, String> {
        let written = text(request, "text")?.trim().to_owned();
        if written.is_empty() {
            return Err("El texto está vacío".into());
        }
        if written.chars().count() > MAX_TEXT {
            return Err(format!("El texto supera los {MAX_TEXT} caracteres"));
        }
        Ok(written)
    };
    let quoted = |id: &str| -> Result<String, String> {
        let message = source
            .message(chat_id, id)?
            .ok_or("Ese mensaje no está en el chat")?;
        Ok(message.text.chars().take(200).collect())
    };
    let change = match op {
        "draft_message" => Change::Draft { text: written()? },
        "send_message" => Change::Send {
            text: written()?,
            reply_to: match request["reply_to"].as_str().filter(|id| !id.is_empty()) {
                Some(id) => Some((id.to_owned(), quoted(id)?)),
                None => None,
            },
        },
        "send_file" => {
            let (path, size) = resolve_file(text(request, "path")?)?;
            let caption = request["caption"].as_str().unwrap_or("").trim().to_owned();
            if caption.chars().count() > MAX_TEXT {
                return Err(format!("El texto supera los {MAX_TEXT} caracteres"));
            }
            Change::SendFile {
                path,
                size,
                caption,
                document: request["as_document"].as_bool().unwrap_or(false),
            }
        }
        "react" => {
            let message = text(request, "message")?;
            let emoji = request["emoji"].as_str().ok_or("Falta 'emoji'")?;
            if emoji.chars().count() > 8 || emoji.chars().any(|c| c.is_ascii_alphanumeric()) {
                return Err("'emoji' debe ser un solo emoji".into());
            }
            Change::React {
                message: message.to_owned(),
                quoted: quoted(message)?,
                emoji: emoji.to_owned(),
            }
        }
        _ => return Err(format!("Operación no permitida: {op}")),
    };
    if change.asks() && !account.connected {
        return Err("La cuenta no está conectada a WhatsApp".into());
    }
    Ok((account.clone(), chat, change))
}

/// The file an agent named, with links resolved, and its size.
fn resolve_file(named: &str) -> Result<(PathBuf, u64), String> {
    if !Path::new(named).is_absolute() {
        return Err("'path' debe ser una ruta completa".into());
    }
    let resolved = std::fs::canonicalize(named).map_err(|_| "No encuentro ese archivo")?;
    let data = std::fs::metadata(&resolved).map_err(|e| e.to_string())?;
    if !data.is_file() || data.len() == 0 {
        return Err("La ruta no es un archivo con contenido".into());
    }
    if data.len() > MAX_FILE {
        return Err("El archivo supera los 100 MiB".into());
    }
    // Windows resolves to the `\\?\C:\` form; show the usual one.
    let plain = resolved
        .to_str()
        .and_then(|p| p.strip_prefix(r"\\?\"))
        .filter(|p| p.as_bytes().get(1) == Some(&b':'))
        .map(PathBuf::from);
    Ok((plain.unwrap_or(resolved), data.len()))
}

/// Returns a received attachment's file, asking the app to fetch it first
/// when it is not on this computer yet.
fn download(
    hub: &Hub,
    request: &Value,
    open: &Open,
    wake: &dyn Fn(),
    patience: Duration,
) -> Result<Value, String> {
    let state = lock(&hub.state).clone();
    if state.locked {
        return Err("ZapFast está bloqueado".into());
    }
    let id = text(request, "account")?;
    let account = state
        .accounts
        .iter()
        .find(|a| a.enabled && a.id == id)
        .ok_or(NOT_AVAILABLE)?;
    let chat_id = text(request, "chat")?;
    let message = text(request, "message")?;
    let source = open(&account.archive)?;
    let chat = source
        .chats()?
        .into_iter()
        .find(|c| c.id == chat_id && !c.locked)
        .ok_or("Chat no disponible")?;
    let found = || -> Result<Attachment, String> {
        source
            .attachment(chat_id, message)?
            .ok_or_else(|| "Ese mensaje no está en el chat o no tiene adjunto".to_string())
    };
    let ready = |a: &Attachment| a.path.as_ref().is_some_and(|p| p.is_file());
    let attachment = found()?;
    if ready(&attachment) {
        return Ok(json!(attachment));
    }
    if !account.connected {
        return Err("La cuenta no está conectada a WhatsApp".into());
    }
    let deadline = Instant::now() + patience;
    let (reply, answer) = channel();
    lock(&hub.jobs).push_back(Job {
        account: account.id.clone(),
        account_label: account.label.clone(),
        chat: chat.id,
        chat_name: chat.name,
        change: Change::Download {
            message: message.to_owned(),
        },
        deadline,
        reply,
    });
    wake();
    answer
        .recv_timeout(patience)
        .map_err(|_| "Sin respuesta en ZapFast; no se descargó".to_string())??;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        let attachment = found()?;
        if ready(&attachment) {
            return Ok(json!(attachment));
        }
    }
    Err("La descarga no terminó; revisa ZapFast o vuelve a pedirla".into())
}

/// Hands a change to the app and waits for its answer.
fn change(
    hub: &Hub,
    request: &Value,
    open: &Open,
    wake: &dyn Fn(),
    patience: Duration,
) -> Result<Value, String> {
    let state = lock(&hub.state).clone();
    let (account, chat, change) = prepare(&state, request, open)?;
    let asks = change.asks();
    if asks && hub.asking.swap(true, Ordering::SeqCst) {
        return Err("Ya hay una confirmación esperando en ZapFast".into());
    }
    let result = (|| -> Result<Value, String> {
        if asks && !hub.count_send(Instant::now()) {
            return Err(format!("Límite de {PER_MINUTE} envíos por minuto"));
        }
        let (reply, answer) = channel();
        let patience = if asks { patience } else { TIMEOUT / 2 };
        lock(&hub.jobs).push_back(Job {
            account: account.id,
            account_label: account.label,
            chat: chat.id,
            chat_name: chat.name,
            change,
            deadline: Instant::now() + patience,
            reply,
        });
        wake();
        // A little longer than the job lives, so an answer given in time is
        // never reported as missing.
        answer
            .recv_timeout(patience + Duration::from_secs(2))
            .map_err(|_| "Sin respuesta en ZapFast; no se hizo nada".to_string())?
            .map(Value::String)
    })();
    if asks {
        hub.asking.store(false, Ordering::SeqCst);
    }
    result
}

/// `text` with the characters a reader cannot see written out, so the
/// confirmation shows everything that would be sent.
pub fn reveal(text: &str) -> String {
    let hidden = |c: char| {
        (c.is_control() && c != '\n')
            || matches!(c,
                '\u{00AD}' | '\u{200B}' | '\u{200C}' | '\u{200E}' | '\u{200F}'
                | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}')
    };
    text.chars()
        .map(|c| {
            if hidden(c) {
                format!("[U+{:04X}]", c as u32)
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Answers one read request. Only the operations named here exist.
pub fn handle(state: &State, request: &Value, open: &Open) -> Result<Value, String> {
    if state.locked {
        return Err("ZapFast está bloqueado".into());
    }
    let op = text(request, "op")?;
    if op == "list_accounts" {
        let accounts: Vec<Value> = state
            .accounts
            .iter()
            .filter(|a| a.enabled)
            .map(|a| json!({"id": a.id, "label": a.label}))
            .collect();
        return Ok(Value::Array(accounts));
    }
    if !matches!(op, "list_chats" | "read_messages" | "search_messages") {
        return Err(format!("Operación no permitida: {op}"));
    }
    let id = text(request, "account")?;
    let account = state
        .accounts
        .iter()
        .find(|a| a.enabled && a.id == id)
        .ok_or(NOT_AVAILABLE)?;
    let source = open(&account.archive)?;
    let chats = source.chats()?;
    let visible = |chat: &str| chats.iter().any(|c| c.id == chat && !c.locked);
    match op {
        "list_chats" => {
            let n = limit(request, 30, 100);
            let rows: Vec<&ChatRow> = chats.iter().filter(|c| !c.locked).take(n).collect();
            Ok(json!(rows))
        }
        "read_messages" => {
            let chat = text(request, "chat")?;
            if !visible(chat) {
                return Err("Chat no disponible".into());
            }
            Ok(json!(source.messages(chat, limit(request, 30, 100))?))
        }
        _ => {
            let n = limit(request, 20, 50);
            let found = source.search(text(request, "query")?, 200)?;
            let rows: Vec<&MessageRow> =
                found.iter().filter(|m| visible(&m.chat)).take(n).collect();
            Ok(json!(rows))
        }
    }
}

fn content_text(message: &Message) -> String {
    let with = |label: &str, extra: &Option<String>| match extra {
        Some(c) if !c.is_empty() => format!("[{label}] {c}"),
        _ => format!("[{label}]"),
    };
    match &message.content {
        Content::Text { text, .. } | Content::Interactive { text, .. } => text.clone(),
        Content::Image { caption, .. } => with("imagen", caption),
        Content::Video { caption, .. } => with("video", caption),
        Content::Audio { .. } => "[audio]".into(),
        Content::Document {
            file_name, caption, ..
        } => with(&format!("documento {file_name}"), caption),
        Content::Poll {
            question, options, ..
        } => format!("[encuesta] {question}: {}", options.join(" / ")),
        Content::PhoneOnly { .. } => "[solo en el teléfono]".into(),
        _ => message.summary(),
    }
}

fn row(message: Message) -> MessageRow {
    let text = content_text(&message);
    MessageRow {
        text,
        sender: message.sender_name.unwrap_or(message.sender),
        chat: message.chat,
        id: message.id,
        from_me: message.from_me,
        timestamp: message.timestamp,
    }
}

impl Source for Archive {
    fn chats(&self) -> Result<Vec<ChatRow>, String> {
        let chats = Archive::chats(self).map_err(|e| e.to_string())?;
        Ok(chats
            .into_iter()
            .map(|c| ChatRow {
                writable: !c.read_only && !c.left && c.kind != ChatKind::Broadcast,
                kind: format!("{:?}", c.kind).to_lowercase(),
                id: c.id,
                name: c.name,
                last_activity: c.last_activity,
                unread: c.unread,
                archived: c.archived,
                locked: c.locked,
            })
            .collect())
    }

    fn messages(&self, chat: &str, limit: usize) -> Result<Vec<MessageRow>, String> {
        let found = Archive::messages(self, chat, None, limit).map_err(|e| e.to_string())?;
        Ok(found.into_iter().map(row).collect())
    }

    fn search(&self, query: &str, limit: usize) -> Result<Vec<MessageRow>, String> {
        let found = Archive::search_messages(self, query, limit).map_err(|e| e.to_string())?;
        Ok(found.into_iter().map(row).collect())
    }

    fn attachment(&self, chat: &str, id: &str) -> Result<Option<Attachment>, String> {
        let found = Archive::message(self, chat, id).map_err(|e| e.to_string())?;
        Ok(found.and_then(|message| {
            message.content.media().map(|media| Attachment {
                mime: media.mime.clone(),
                size: media.size,
                path: media.path.clone(),
            })
        }))
    }

    fn message(&self, chat: &str, id: &str) -> Result<Option<MessageRow>, String> {
        let found = Archive::message(self, chat, id).map_err(|e| e.to_string())?;
        Ok(found.map(row))
    }
}

fn open_archive(path: &Path) -> Result<Box<dyn Source>, String> {
    Archive::open_read_only(path)
        .map(|a| Box::new(a) as Box<dyn Source>)
        .map_err(|e| format!("{e:#}"))
}

fn token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// One line per request. Never message text or search words.
fn record(log: &Path, request: &Value, ok: bool) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let field = |key: &str| -> String {
        request[key]
            .as_str()
            .unwrap_or("-")
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect()
    };
    let line = format!(
        "{now}\t{}\t{}\t{}\t{}\n",
        field("op"),
        field("account"),
        field("chat"),
        if ok { "ok" } else { "rechazado" }
    );
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

pub type Opener = fn(&Path) -> Result<Box<dyn Source>, String>;
pub type Wake = Arc<dyn Fn() + Send + Sync>;

fn serve(
    mut stream: TcpStream,
    secret: &str,
    hub: &Hub,
    log: &Path,
    open: Opener,
    wake: &Wake,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&stream).take(MAX_REQUEST)).read_line(&mut line)?;
    let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    let result = if request["token"].as_str() == Some(secret) {
        let result = if request["op"].as_str().is_some_and(is_change) {
            change(hub, &request, &open, wake.as_ref(), CONFIRM_TIME)
        } else if request["op"] == "download_attachment" {
            download(hub, &request, &open, wake.as_ref(), DOWNLOAD_TIME)
        } else {
            let state = lock(&hub.state).clone();
            handle(&state, &request, &open)
        };
        record(log, &request, result.is_ok());
        result
    } else {
        Err("Clave inválida".into())
    };
    let reply = match result {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(error) => json!({"ok": false, "error": error}),
    };
    writeln!(stream, "{reply}")
}

/// Starts listening and leaves the endpoint in the private runtime folder.
/// The app keeps the hub's state current and runs its jobs; `wake` asks it
/// for a frame.
pub fn start(runtime: &Path, log: PathBuf, wake: Wake) -> std::io::Result<Shared> {
    listen(runtime, log, wake, open_archive)
}

fn listen(runtime: &Path, log: PathBuf, wake: Wake, open: Opener) -> std::io::Result<Shared> {
    std::fs::create_dir_all(runtime)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let secret: Arc<str> = token()?.into();
    std::fs::write(
        runtime.join(ENDPOINT),
        json!({"port": port, "token": &*secret}).to_string(),
    )?;
    let shared = Shared::default();
    let hub = shared.clone();
    std::thread::Builder::new()
        .name("agent".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let (secret, hub, log, wake) =
                    (secret.clone(), hub.clone(), log.clone(), wake.clone());
                // A confirmation takes minutes; reads go on meanwhile.
                std::thread::spawn(move || {
                    if let Err(error) = serve(stream, &secret, &hub, &log, open, &wake) {
                        log::warn!("agent: {error}");
                    }
                });
            }
        })?;
    Ok(shared)
}

fn exchange(port: u16, request: &Value) -> Result<Value, String> {
    let closed = |_: std::io::Error| "Abre ZapFast".to_string();
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).map_err(closed)?;
    let patience = if request["op"].as_str().is_some_and(is_change) {
        CONFIRM_TIME + TIMEOUT
    } else if request["op"] == "download_attachment" {
        DOWNLOAD_TIME + TIMEOUT
    } else {
        TIMEOUT
    };
    stream.set_read_timeout(Some(patience)).map_err(closed)?;
    writeln!(stream, "{request}").map_err(closed)?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(closed)?;
    serde_json::from_str(&line).map_err(|e| e.to_string())
}

/// Sends one request to the running copy.
pub fn request(runtime: &Path, mut request: Value) -> Result<Value, String> {
    let endpoint: Value = std::fs::read(runtime.join(ENDPOINT))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or("Abre ZapFast")?;
    request["token"] = endpoint["token"].clone();
    let port = endpoint["port"].as_u64().ok_or("Abre ZapFast")? as u16;
    let reply = exchange(port, &request)?;
    if reply["ok"] == json!(true) {
        Ok(reply["data"].clone())
    } else {
        Err(reply["error"].as_str().unwrap_or("Error").to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake;

    fn chat(id: &str, locked: bool) -> ChatRow {
        ChatRow {
            id: id.into(),
            name: id.into(),
            kind: "direct".into(),
            last_activity: 1,
            unread: 0,
            archived: false,
            locked,
            writable: id != "canal",
        }
    }

    fn message(chat: &str) -> MessageRow {
        MessageRow {
            chat: chat.into(),
            id: "m".into(),
            sender: "s".into(),
            from_me: false,
            timestamp: 1,
            text: "hola".into(),
        }
    }

    impl Source for Fake {
        fn chats(&self) -> Result<Vec<ChatRow>, String> {
            Ok(vec![
                chat("abierto", false),
                chat("secreto", true),
                chat("canal", false),
            ])
        }
        fn messages(&self, id: &str, _: usize) -> Result<Vec<MessageRow>, String> {
            Ok(vec![message(id)])
        }
        fn search(&self, _: &str, _: usize) -> Result<Vec<MessageRow>, String> {
            Ok(vec![message("abierto"), message("secreto")])
        }
        fn attachment(&self, _: &str, id: &str) -> Result<Option<Attachment>, String> {
            Ok((id == "m" || id == "local").then(|| Attachment {
                mime: "image/jpeg".into(),
                size: 1,
                // Any file that exists stands for a downloaded one.
                path: (id == "local").then(|| std::env::current_exe().unwrap()),
            }))
        }
        fn message(&self, chat: &str, id: &str) -> Result<Option<MessageRow>, String> {
            Ok((id == "m").then(|| message(chat)))
        }
    }

    fn state(locked: bool, enabled: bool) -> State {
        State {
            locked,
            accounts: vec![AccountInfo {
                id: "1".into(),
                label: "Yo".into(),
                archive: "x".into(),
                enabled,
                connected: true,
            }],
        }
    }

    fn fake(_: &Path) -> Result<Box<dyn Source>, String> {
        Ok(Box::new(Fake))
    }

    fn run(state: &State, request: Value) -> Result<Value, String> {
        handle(state, &request, &fake)
    }

    fn send(chat: &str) -> Value {
        json!({"op": "send_message", "account": "1", "chat": chat, "text": "hola"})
    }

    #[test]
    fn changes_are_checked_first() {
        let s = state(false, true);
        assert!(prepare(&s, &send("abierto"), &fake).is_ok());
        assert!(prepare(&s, &send("secreto"), &fake).is_err());
        assert!(prepare(&s, &send("canal"), &fake).is_err());
        assert!(prepare(&s, &send("otro"), &fake).is_err());
        assert!(prepare(&state(true, true), &send("abierto"), &fake).is_err());
        assert!(prepare(&state(false, false), &send("abierto"), &fake).is_err());
        let mut offline = state(false, true);
        offline.accounts[0].connected = false;
        assert!(prepare(&offline, &send("abierto"), &fake).is_err());
        let react = json!({"op": "react", "account": "1", "chat": "abierto",
                           "message": "no", "emoji": "\u{1F44D}"});
        assert!(prepare(&s, &react, &fake).is_err());
    }

    #[test]
    fn a_file_is_checked_and_asked_about() {
        let s = state(false, true);
        let file = |path: &Path| json!({"op": "send_file", "account": "1", "chat": "abierto", "path": path});
        let me = std::env::temp_dir().join(format!("zf-agent-file-{}", std::process::id()));
        std::fs::write(&me, "hola").unwrap();
        let (_, _, change) = prepare(&s, &file(&me), &fake).unwrap();
        assert!(change.asks());
        assert!(prepare(&s, &file(Path::new("relativo.txt")), &fake).is_err());
        assert!(prepare(&s, &file(&std::env::temp_dir()), &fake).is_err());
        let _ = std::fs::remove_file(&me);
    }

    #[test]
    fn a_download_returns_the_file_or_queues_it() {
        let hub = Arc::new(Hub::default());
        hub.publish(state(false, true));
        let ask = |id: &str| json!({"op": "download_attachment", "account": "1", "chat": "abierto", "message": id});
        assert!(download(&hub, &ask("local"), &fake, &|| {}, Duration::ZERO).is_ok());
        assert!(hub.next_job().is_none());
        assert!(download(&hub, &ask("no"), &fake, &|| {}, Duration::ZERO).is_err());
        let owner = hub.clone();
        let wake = move || {
            let job = owner.next_job().unwrap();
            assert!(!job.change.asks());
            job.reply.send(Ok(String::new())).unwrap();
        };
        assert!(download(&hub, &ask("m"), &fake, &wake, Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_send_waits_for_the_owner() {
        let hub = Arc::new(Hub::default());
        hub.publish(state(false, true));
        let owner = hub.clone();
        let wake = move || {
            let job = owner.next_job().unwrap();
            assert!(job.change.asks());
            job.reply.send(Err("Denegado".into())).unwrap();
        };
        let answer = change(&hub, &send("abierto"), &fake, &wake, CONFIRM_TIME);
        assert_eq!(answer, Err("Denegado".into()));
    }

    #[test]
    fn silence_sends_nothing() {
        let hub = Hub::default();
        hub.publish(state(false, true));
        let answer = change(&hub, &send("abierto"), &fake, &|| {}, Duration::ZERO);
        assert!(answer.is_err());
        assert!(hub.next_job().unwrap().deadline <= Instant::now());
    }

    #[test]
    fn sends_are_limited_each_minute() {
        let hub = Hub::default();
        let now = Instant::now();
        for _ in 0..PER_MINUTE {
            assert!(hub.count_send(now));
        }
        assert!(!hub.count_send(now));
        assert!(hub.count_send(now + Duration::from_secs(61)));
    }

    #[test]
    fn invisible_characters_are_written_out() {
        assert_eq!(reveal("a\u{202E}b\nc"), "a[U+202E]b\nc");
    }

    #[test]
    fn a_locked_app_refuses() {
        assert!(run(&state(true, true), json!({"op": "list_accounts"})).is_err());
    }

    #[test]
    fn a_disabled_account_is_invisible() {
        let s = state(false, false);
        assert_eq!(run(&s, json!({"op": "list_accounts"})).unwrap(), json!([]));
        assert!(run(&s, json!({"op": "list_chats", "account": "1"})).is_err());
    }

    #[test]
    fn locked_chats_never_show() {
        let s = state(false, true);
        let chats = run(&s, json!({"op": "list_chats", "account": "1"})).unwrap();
        assert_eq!(chats.as_array().unwrap().len(), 2);
        let read = json!({"op": "read_messages", "account": "1", "chat": "secreto"});
        assert!(run(&s, read).is_err());
        let search = json!({"op": "search_messages", "account": "1", "query": "hola"});
        assert_eq!(run(&s, search).unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn unknown_operations_are_refused() {
        let other = json!({"op": "delete_chat", "account": "1"});
        assert!(run(&state(false, true), other).is_err());
    }

    #[test]
    fn the_server_wants_its_token() {
        let dir = std::env::temp_dir().join(format!("zf-agent-{}", std::process::id()));
        let shared = listen(&dir, dir.join("agent.log"), Arc::new(|| {}), fake).unwrap();
        shared.publish(state(false, true));
        assert!(request(&dir, json!({"op": "list_accounts"})).is_ok());
        let endpoint: Value =
            serde_json::from_slice(&std::fs::read(dir.join(ENDPOINT)).unwrap()).unwrap();
        let port = endpoint["port"].as_u64().unwrap() as u16;
        let reply = exchange(port, &json!({"op": "list_accounts", "token": "mala"})).unwrap();
        assert_eq!(reply["ok"], json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
