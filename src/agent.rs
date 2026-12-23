//! Read-only access for an agent on this computer (MCP).
//!
//! A loopback server with a new token on every start. It reads the archive of
//! the accounts whose owner turned access on, refuses while ZapFast is locked,
//! and never shows locked chats.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::archive::Archive;
use crate::model::{Content, Message};

/// Where the running copy leaves its port and token.
pub const ENDPOINT: &str = "agent.json";
const MAX_REQUEST: u64 = 8 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct AccountInfo {
    pub id: String,
    pub label: String,
    pub archive: PathBuf,
    pub enabled: bool,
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

pub type Shared = Arc<Mutex<State>>;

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

pub trait Source {
    fn chats(&self) -> Result<Vec<ChatRow>, String>;
    fn messages(&self, chat: &str, limit: usize) -> Result<Vec<MessageRow>, String>;
    fn search(&self, query: &str, limit: usize) -> Result<Vec<MessageRow>, String>;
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

/// Answers one request. Only the read operations named here exist.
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
        .ok_or(
            "Cuenta no disponible. Actívala en ZapFast, en Ajustes: 'Let AI agents read this account'",
        )?;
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

fn serve(mut stream: TcpStream, secret: &str, shared: &Shared, log: &Path) -> std::io::Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&stream).take(MAX_REQUEST)).read_line(&mut line)?;
    let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    let result = if request["token"].as_str() == Some(secret) {
        let state = shared.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let result = handle(&state, &request, &open_archive);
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
/// The app keeps the returned state current.
pub fn start(runtime: &Path, log: PathBuf) -> std::io::Result<Shared> {
    std::fs::create_dir_all(runtime)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let secret = token()?;
    std::fs::write(
        runtime.join(ENDPOINT),
        json!({"port": port, "token": secret}).to_string(),
    )?;
    let shared = Shared::default();
    let published = shared.clone();
    std::thread::Builder::new()
        .name("agent".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Err(error) = serve(stream, &secret, &published, &log) {
                    log::warn!("agent: {error}");
                }
            }
        })?;
    Ok(shared)
}

fn exchange(port: u16, request: &Value) -> Result<Value, String> {
    let closed = |_: std::io::Error| "Abre ZapFast".to_string();
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).map_err(closed)?;
    stream.set_read_timeout(Some(TIMEOUT)).map_err(closed)?;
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
            Ok(vec![chat("abierto", false), chat("secreto", true)])
        }
        fn messages(&self, id: &str, _: usize) -> Result<Vec<MessageRow>, String> {
            Ok(vec![message(id)])
        }
        fn search(&self, _: &str, _: usize) -> Result<Vec<MessageRow>, String> {
            Ok(vec![message("abierto"), message("secreto")])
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
            }],
        }
    }

    fn run(state: &State, request: Value) -> Result<Value, String> {
        handle(state, &request, &|_| Ok(Box::new(Fake) as Box<dyn Source>))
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
        assert_eq!(chats.as_array().unwrap().len(), 1);
        let read = json!({"op": "read_messages", "account": "1", "chat": "secreto"});
        assert!(run(&s, read).is_err());
        let search = json!({"op": "search_messages", "account": "1", "query": "hola"});
        assert_eq!(run(&s, search).unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn unknown_operations_are_refused() {
        let send = json!({"op": "send_message", "account": "1"});
        assert!(run(&state(false, true), send).is_err());
    }

    #[test]
    fn the_server_wants_its_token() {
        let dir = std::env::temp_dir().join(format!("zf-agent-{}", std::process::id()));
        let shared = start(&dir, dir.join("agent.log")).unwrap();
        *shared.lock().unwrap() = state(false, true);
        assert!(request(&dir, json!({"op": "list_accounts"})).is_ok());
        let endpoint: Value =
            serde_json::from_slice(&std::fs::read(dir.join(ENDPOINT)).unwrap()).unwrap();
        let port = endpoint["port"].as_u64().unwrap() as u16;
        let reply = exchange(port, &json!({"op": "list_accounts", "token": "mala"})).unwrap();
        assert_eq!(reply["ok"], json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
