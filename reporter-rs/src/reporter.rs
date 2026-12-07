//! Reporter de sesiones: vigila transcripts de Claude Code, Cursor y Codex y los
//! reporta al server de Pixel Office por WebSocket. Espejo de `pixel-office-reporter.js`
//! (`scan`, `startSession`, `readNewLines`, `connect`).

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tungstenite::{Error as WsError, Message, WebSocket};

use crate::claude;
use crate::codex;
use crate::cursor::CursorParser;
use crate::json::Js;
use crate::usage::{self, UsageConfig};
use crate::util::{
    self, basename, dirname, encode_uri_component, extname, hostname, is_dir, join, log, now_ms,
    readdir, read_range, stat, AUTO_DETECT_MAX_AGE_MS, IDLE_TIMEOUT_MS, RECONNECT_DELAY_MS,
    SCAN_INTERVAL_MS,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Cursor,
    Codex,
}

impl Agent {
    fn as_str(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Cursor => "cursor",
            Agent::Codex => "codex",
        }
    }
}

/// Espera mínima y máxima del ciclo (el tope evita dormir de más si un deadline se corre).
const TICK_MIN: Duration = Duration::from_millis(5);
const TICK_MAX: Duration = Duration::from_millis(250);
/// Lectura del socket al drenar: sólo lo que ya llegó.
const SOCKET_READ_TIMEOUT: Duration = Duration::from_millis(5);
/// Poll de cada sesión (`setInterval(…, 1000)` del JS).
const SESSION_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Paso de espera del hilo de /usage para poder cortar en el stop.
const USAGE_SLEEP_STEP: Duration = Duration::from_millis(250);
/// Puerto cuando la URL no lo trae.
const DEFAULT_WS_PORT: u16 = 80;
/// Sin argumentos ni `PIXEL_OFFICE_SERVER`: el server que `auto-launch.ps1` le
/// pasa hoy al reporter JS.
const DEFAULT_SERVER_URL: &str = "ws://pixel.lab:3300/ws/report";

/// Poller de /usage del reporter anterior. Nunca dos a la vez: el viejo puede
/// quedar entre el refresh y el guardado del token rotado.
static PREVIOUS_POLLER: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);

#[derive(Clone)]
pub struct Config {
    pub server_url: String,
    pub machine_id: String,
    pub claude_root: String,
    pub cursor_root: String,
    pub codex_root: String,
}

impl Config {
    pub fn from_env(arg_url: Option<String>) -> Config {
        let home = util::home_dir();
        Config {
            server_url: arg_url
                .or_else(|| std::env::var("PIXEL_OFFICE_SERVER").ok())
                .unwrap_or_else(|| DEFAULT_SERVER_URL.into()),
            machine_id: std::env::var("PIXEL_OFFICE_MACHINE_ID").unwrap_or_else(|_| hostname()),
            claude_root: claude::claude_projects_root(&home),
            cursor_root: codex::cursor_projects_root(&home),
            codex_root: std::env::var("CODEX_SESSIONS_DIR")
                .unwrap_or_else(|_| codex::codex_sessions_root(&home)),
        }
    }
}

struct Session {
    session_id: String,
    offset: u64,
    line_buffer: String,
    folder_name: String,
    file_path: String,
    agent: Agent,
    cursor_parser: CursorParser,
    next_poll: Instant,
}

pub struct Reporter {
    cfg: Config,
    ws: Option<WebSocket<TcpStream>>,
    connected: bool,
    /// El socket falló: al cierre se limpian las sesiones (sin `session-end`).
    close_pending: bool,
    reconnect_at: Option<Instant>,
    /// filePath → sesión, en orden de inserción (como el Map de JS).
    sessions: Vec<Session>,
    /// filePath → mtimeMs al momento de saltarlo (re-detectar si cambia).
    skipped: Vec<(String, f64)>,
    next_scan: Instant,
    usage_cache: Vec<Js>,
    usage_rx: Receiver<Vec<Js>>,
    usage_stop: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
}

/// Hilo aparte: refresca las fuentes de /usage cada 60 s y las manda al hilo del
/// socket (equivalente al event loop de Node, donde el fetch no bloquea).
fn spawn_usage_poller(cfg: UsageConfig, stop: Arc<AtomicBool>, tx: Sender<Vec<Js>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut state = usage::UsageState::default();
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let sources = usage::compute_usage_sources(&cfg, &mut state);
            if tx.send(sources).is_err() {
                break;
            }
            let mut waited = 0_u64;
            while waited < usage::USAGE_POLL_INTERVAL_MS && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(USAGE_SLEEP_STEP);
                waited += USAGE_SLEEP_STEP.as_millis() as u64;
            }
        }
    })
}

/// Conecta un `ws://host:port/path` con timeout de TCP (JS no lo tiene: queda
/// esperando el SYN del SO). `wss://` no está soportado.
fn connect_ws(url: &str) -> Result<WebSocket<TcpStream>, String> {
    let rest = url.strip_prefix("ws://").ok_or("solo se soporta ws://")?;
    let (authority, _path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rfind(':') {
        Some(i) if !authority[i + 1..].is_empty() && authority[i + 1..].bytes().all(|b| b.is_ascii_digit()) => {
            (&authority[..i], authority[i + 1..].parse::<u16>().unwrap_or(DEFAULT_WS_PORT))
        }
        _ => (authority, DEFAULT_WS_PORT),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<_> = (host, port).to_socket_addrs().map_err(|e| e.to_string())?.collect();
    let mut last_err = String::from("sin direcciones");
    for addr in addrs {
        // Igual que libuv: no bloqueante, un puerto cerrado falla en el acto.
        match crate::net::connect_nonblocking(addr, crate::net::CONNECT_TIMEOUT) {
            Ok(stream) => {
                let (ws, _resp) = tungstenite::client(url, stream).map_err(|e| e.to_string())?;
                set_initial_read_timeout(&ws);
                return Ok(ws);
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(last_err)
}

fn set_initial_read_timeout(ws: &WebSocket<TcpStream>) {
    let _ = ws.get_ref().set_read_timeout(Some(SOCKET_READ_TIMEOUT));
}

impl Reporter {
    /// Arranca el reporter: banner, conexión inmediata y polling de /usage.
    pub fn start(cfg: Config, usage_cfg: UsageConfig, shutdown: Arc<AtomicBool>) -> Reporter {
        log("Pixel Office Reporter");
        log(&format!("Machine ID: {}", cfg.machine_id));
        log(&format!("Claude projects: {}", cfg.claude_root));
        log(&format!("Cursor projects: {}", cfg.cursor_root));
        log(&format!("Codex sessions: {}", cfg.codex_root));
        log(&format!("Server: {}", cfg.server_url));

        let (tx, usage_rx) = std::sync::mpsc::channel();
        let usage_stop = Arc::new(AtomicBool::new(false));
        // Se espera al poller anterior (ya parado) antes de lanzar otro.
        let previous = PREVIOUS_POLLER.lock().expect("poisoned").take();
        if let Some(h) = previous {
            let _ = h.join();
        }
        let poller = spawn_usage_poller(usage_cfg, Arc::clone(&usage_stop), tx);
        *PREVIOUS_POLLER.lock().expect("poisoned") = Some(poller);

        let mut r = Reporter {
            cfg,
            ws: None,
            connected: false,
            close_pending: false,
            reconnect_at: None,
            sessions: Vec::new(),
            skipped: Vec::new(),
            next_scan: Instant::now() + Duration::from_millis(SCAN_INTERVAL_MS),
            usage_cache: Vec::new(),
            usage_rx,
            usage_stop,
            shutdown,
        };
        r.connect();
        r
    }

    /// Un ciclo del event loop: drena el socket, atiende los vencimientos y espera
    /// hasta el próximo. Devuelve `false` cuando hubo shutdown.
    pub fn tick(&mut self) -> bool {
        if self.shutdown.load(Ordering::Relaxed) {
            self.shutdown();
            return false;
        }
        let now = Instant::now();
        if let Some(t) = self.reconnect_at {
            if now >= t {
                self.reconnect_at = None;
                self.connect();
            }
        }
        if !self.close_pending {
            // Se saca el socket del struct para poder marcar la caída desde `drain_socket`.
            if let Some(mut ws) = self.ws.take() {
                self.drain_socket(&mut ws);
                if self.connected {
                    self.ws = Some(ws);
                }
            }
        }
        if self.close_pending {
            self.finish_close();
        }
        self.poll_sessions(now);
        if now >= self.next_scan {
            self.next_scan += Duration::from_millis(SCAN_INTERVAL_MS);
            if self.connected {
                self.scan();
            }
        }
        if self.close_pending {
            self.finish_close();
        }
        while let Ok(sources) = self.usage_rx.try_recv() {
            self.usage_cache = sources;
        }
        self.wait();
        !self.shutdown.load(Ordering::Relaxed)
    }

    /// Claude Code dejó de correr: como el `Stop-Process -Force` del script, se
    /// corta el socket sin `session-end` (el server limpia al ver el cierre).
    pub fn stop(&mut self) {
        self.usage_stop.store(true, Ordering::Relaxed);
        self.connected = false;
        self.ws = None;
        self.sessions.clear();
        self.reconnect_at = None;
        self.close_pending = false;
    }

    /// Ctrl+C (el SIGINT del JS): `session-end` por sesión y cierre del socket.
    pub fn shutdown(&mut self) {
        self.usage_stop.store(true, Ordering::Relaxed);
        log("Shutting down...");
        for path in self.snapshot_paths() {
            self.end_session(&path);
        }
        self.connected = false;
        if let Some(mut ws) = self.ws.take() {
            let _ = ws.close(None);
        }
        self.sessions.clear();
        self.reconnect_at = None;
        self.close_pending = false;
    }

    /// Espera hasta el vencimiento más cercano (scan, reconexión, poll de 1 s),
    /// leyendo el socket con timeout para no bloquear.
    fn wait(&mut self) {
        let now = Instant::now();
        let mut next = self.next_scan;
        if let Some(t) = self.reconnect_at {
            next = next.min(t);
        }
        for s in &self.sessions {
            next = next.min(s.next_poll);
        }
        let until = (next - now).clamp(TICK_MIN, TICK_MAX);
        if self.close_pending || !self.connected {
            std::thread::sleep(until);
            return;
        }
        let Some(ws) = self.ws.as_mut() else { return };
        if ws.get_ref().set_read_timeout(Some(until)).is_err() {
            self.drop_connection();
            return;
        }
        match ws.read() {
            Ok(_) | Err(WsError::Io(_)) => {}
            Err(_) => self.drop_connection(),
        }
    }

    fn drain_socket(&mut self, ws: &mut WebSocket<TcpStream>) {
        if ws.get_ref().set_read_timeout(Some(SOCKET_READ_TIMEOUT)).is_err() {
            self.drop_connection();
            return;
        }
        loop {
            match ws.read() {
                // El reporter JS no registra handler de mensajes entrantes.
                Ok(Message::Text(_))
                | Ok(Message::Binary(_))
                | Ok(Message::Ping(_))
                | Ok(Message::Pong(_))
                | Ok(Message::Frame(_)) => continue,
                Ok(Message::Close(_)) => {
                    let _ = ws.flush();
                    self.drop_connection();
                    break;
                }
                Err(WsError::Io(e))
                    if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
                {
                    break
                }
                Err(_) => {
                    self.drop_connection();
                    break;
                }
            }
        }
    }

    /// Cierre del socket (remoto o local): se limpiarán las sesiones sin mandar
    /// `session-end` (el server limpia por su cuenta).
    fn drop_connection(&mut self) {
        self.ws = None;
        self.connected = false;
        self.close_pending = true;
        self.reconnect_at = Some(Instant::now() + Duration::from_millis(RECONNECT_DELAY_MS));
        log(&format!("Disconnected. Reconnecting in {}s...", RECONNECT_DELAY_MS / 1000));
    }

    fn finish_close(&mut self) {
        if self.close_pending {
            self.close_pending = false;
            self.sessions.clear();
        }
    }

    /// `connect()`: `${SERVER_URL}?machineId=…`, reconexión a los 5 s si falla.
    fn connect(&mut self) {
        let url = format!(
            "{}?machineId={}",
            self.cfg.server_url,
            encode_uri_component(&self.cfg.machine_id)
        );
        log(&format!(
            "Connecting to {} as \"{}\"...",
            self.cfg.server_url, self.cfg.machine_id
        ));
        match connect_ws(&url) {
            Ok(ws) => {
                self.ws = Some(ws);
                self.connected = true;
                log("Connected to Pixel Office server");
                self.scan(); // Escaneo inicial al conectar
            }
            // En JS el error dispara `close`, que re-conecta a los RECONNECT_DELAY_MS.
            Err(e) => {
                log(&format!("connect error: {e}"));
                self.connected = false;
                self.close_pending = false;
                self.reconnect_at = Some(Instant::now() + Duration::from_millis(RECONNECT_DELAY_MS));
                log(&format!("Disconnected. Reconnecting in {}s...", RECONNECT_DELAY_MS / 1000));
            }
        }
    }

    /// `send(msg)`: no-op si no hay conexión.
    fn send(&mut self, msg: &Js) {
        if !self.connected {
            return;
        }
        let Some(ws) = self.ws.as_mut() else { return };
        let sent = ws.send(Message::text(msg.stringify())).and_then(|_| ws.flush());
        if sent.is_err() {
            self.drop_connection();
        }
    }

    fn send_line(&mut self, session_id: &str, line: &str) {
        self.send(&Js::obj(vec![
            ("type", Js::str("session-line")),
            ("sessionId", Js::str(session_id)),
            ("line", Js::str(line)),
        ]));
    }

    fn session_index(&self, file_path: &str) -> Option<usize> {
        self.sessions.iter().position(|s| s.file_path == file_path)
    }

    fn snapshot_paths(&self) -> Vec<String> {
        self.sessions.iter().map(|s| s.file_path.clone()).collect()
    }

    /// `scan()`: detecta sesiones activas de todos los proveedores.
    fn scan(&mut self) {
        if !self.connected {
            return;
        }
        let claude_files = self.scan_claude_files();
        let cursor_files = self.scan_cursor_files();
        // Los rollouts de Codex se listan una vez (por fecha) y se reutilizan.
        let codex_rollouts =
            codex::list_recent_codex_rollouts(&self.cfg.codex_root, AUTO_DETECT_MAX_AGE_MS, now_ms());
        let codex_files = self.scan_codex_files(&codex_rollouts);

        // Mapa único filePath → agentType
        let mut all_active: Vec<(String, Agent)> = Vec::new();
        for (files, agent) in [
            (claude_files, Agent::Claude),
            (cursor_files, Agent::Cursor),
            (codex_files, Agent::Codex),
        ] {
            for f in files {
                all_active.push((f, agent));
            }
        }

        // Arrancar las sesiones que todavía no se siguen
        for (file, agent) in &all_active {
            if self.session_index(file).is_some() {
                continue;
            }
            // Los transcripts de Cursor viven en <projDir>/agent-transcripts/<file>
            let proj_dir = if *agent == Agent::Cursor { dirname(&dirname(file)) } else { dirname(file) };
            self.start_session(file, &proj_dir, *agent);
        }

        // Terminar las que ya no están activas o llevan mucho tiempo inactivas
        for path in self.snapshot_paths() {
            let Some((file, _)) = all_active.iter().find(|(f, _)| f == &path) else {
                self.end_session(&path);
                continue;
            };
            if let Some((mtime, _)) = stat(file) {
                if now_ms() as f64 - mtime > IDLE_TIMEOUT_MS as f64 {
                    let name = self
                        .session_index(&path)
                        .map(|i| self.sessions[i].folder_name.clone())
                        .unwrap_or_default();
                    log(&format!("Idle timeout: {}", if name.is_empty() { path.clone() } else { name }));
                    self.skipped.retain(|(f, _)| f != &path);
                    self.skipped.push((path.clone(), mtime));
                    self.end_session(&path);
                }
            }
        }

        // Ocupación de la ventana de contexto de cada sesión seguida
        self.report_session_contexts();

        // Heartbeat del panel /usage (cacheado; se refresca en su propio intervalo)
        if !self.usage_cache.is_empty() {
            self.send(&Js::obj(vec![
                ("type", Js::str("usage-report")),
                ("sources", Js::Arr(self.usage_cache.clone())),
            ]));
        }
    }

    /// `skippedFiles`: true si el archivo sigue saltado (el mtime no avanzó).
    fn check_skipped(&mut self, file: &str, mtime: f64, label: &str) -> bool {
        let Some(i) = self.skipped.iter().position(|(f, _)| f == file) else {
            return false;
        };
        if mtime <= self.skipped[i].1 {
            return true;
        }
        self.skipped.remove(i);
        log(label);
        false
    }

    /// `scanClaudeFiles()`.
    fn scan_claude_files(&mut self) -> Vec<String> {
        let root = self.cfg.claude_root.clone();
        let Some(names) = readdir(&root) else {
            return Vec::new();
        };
        let project_dirs: Vec<String> = names.iter().map(|d| join(&root, d)).filter(|d| is_dir(d)).collect();
        let now = now_ms() as f64;
        let mut active = Vec::new();
        for proj_dir in project_dirs {
            let Some(files) = readdir(&proj_dir) else { continue };
            for name in files {
                if !name.ends_with(".jsonl") {
                    continue;
                }
                let file = join(&proj_dir, &name);
                let Some((mtime, _)) = stat(&file) else { continue };
                if now - mtime > AUTO_DETECT_MAX_AGE_MS as f64 {
                    continue;
                }
                if claude::has_exit_command(&file) {
                    continue;
                }
                let label = format!("Re-detected activity: {}", basename(&file, ".jsonl"));
                if self.check_skipped(&file, mtime, &label) {
                    continue;
                }
                active.push(file);
            }
        }
        active
    }

    /// `scanCursorFiles()`.
    fn scan_cursor_files(&mut self) -> Vec<String> {
        let root = self.cfg.cursor_root.clone();
        let Some(names) = readdir(&root) else {
            return Vec::new();
        };
        let project_dirs: Vec<String> = names.iter().map(|d| join(&root, d)).filter(|d| is_dir(d)).collect();
        let now = now_ms() as f64;
        let mut active = Vec::new();
        for proj_dir in project_dirs {
            let transcript_dir = join(&proj_dir, "agent-transcripts");
            let Some(files) = readdir(&transcript_dir) else { continue };
            for name in files {
                if !(name.ends_with(".txt") || name.ends_with(".jsonl")) {
                    continue;
                }
                let file = join(&transcript_dir, &name);
                let Some((mtime, _)) = stat(&file) else { continue };
                if now - mtime > AUTO_DETECT_MAX_AGE_MS as f64 {
                    continue;
                }
                let label = format!("Re-detected Cursor activity: {name}");
                if self.check_skipped(&file, mtime, &label) {
                    continue;
                }
                active.push(file);
            }
        }
        active
    }

    /// `scanCodexFiles(rollouts)`.
    fn scan_codex_files(&mut self, rollouts: &[String]) -> Vec<String> {
        let now = now_ms() as f64;
        let mut active = Vec::new();
        for file in rollouts {
            let Some((mtime, _)) = stat(file) else { continue };
            if now - mtime > AUTO_DETECT_MAX_AGE_MS as f64 {
                continue;
            }
            let label = format!("Re-detected Codex activity: {}", basename(file, ""));
            if self.check_skipped(file, mtime, &label) {
                continue;
            }
            active.push(file.clone());
        }
        active
    }

    /// `startSession(filePath, projDir, agentType)`.
    fn start_session(&mut self, file_path: &str, proj_dir: &str, agent: Agent) {
        let ext = if agent == Agent::Cursor { extname(file_path) } else { ".jsonl".to_string() };
        let raw_id = basename(file_path, &ext);
        let session_id = if agent == Agent::Claude { raw_id } else { format!("{}-{}", agent.as_str(), raw_id) };
        // Codex guarda por fecha, no por proyecto: la carpeta sale del cwd del header.
        let folder_name = if agent == Agent::Codex {
            let from_cwd = codex::folder_from_cwd(&codex::read_codex_cwd(file_path));
            if from_cwd.is_empty() { "codex".to_string() } else { from_cwd }
        } else {
            claude::resolve_folder_name(&basename(proj_dir, ""))
        };

        let mut offset = 0_u64;
        let mut replay_lines: Vec<String> = Vec::new();
        let mut cursor_parser = CursorParser::default();
        if let Some((content, len)) = util::read_utf8_with_len(file_path) {
            offset = len as u64;
            match agent {
                Agent::Claude => {
                    for line in content.split('\n') {
                        if !line.trim().is_empty() {
                            replay_lines.push(line.to_string());
                        }
                    }
                }
                Agent::Cursor => {
                    for line in content.split('\n') {
                        replay_lines.extend(cursor_parser.parse_line(line));
                    }
                    replay_lines.extend(cursor_parser.flush_pending());
                }
                Agent::Codex => {
                    for line in content.split('\n') {
                        if !line.trim().is_empty() {
                            match codex::parse_codex_line(line) {
                                Some(recs) => replay_lines.extend(recs),
                                None => break,
                            }
                        }
                    }
                }
            }
        }

        let session = Session {
            session_id: session_id.clone(),
            offset,
            line_buffer: String::new(),
            folder_name: folder_name.clone(),
            file_path: file_path.to_string(),
            agent,
            cursor_parser,
            next_poll: Instant::now() + SESSION_POLL_INTERVAL,
        };
        self.sessions.push(session);

        self.send(&Js::obj(vec![
            ("type", Js::str("session-start")),
            ("sessionId", Js::str(&session_id)),
            ("folderName", Js::str(&folder_name)),
            ("agentType", Js::str(agent.as_str())),
        ]));
        for line in &replay_lines {
            self.send_line(&session_id, line);
        }
        self.send(&Js::obj(vec![
            ("type", Js::str("session-replay-done")),
            ("sessionId", Js::str(&session_id)),
        ]));
        log(&format!("Tracking [{}]: {}/{}", agent.as_str(), folder_name, session_id));
    }

    /// `endSession(filePath)`.
    fn end_session(&mut self, file_path: &str) {
        let Some(i) = self.session_index(file_path) else { return };
        let session = self.sessions.remove(i);
        self.send(&Js::obj(vec![
            ("type", Js::str("session-end")),
            ("sessionId", Js::str(&session.session_id)),
        ]));
        log(&format!("Ended: {}/{}", session.folder_name, session.session_id));
    }

    /// Poll de 1 s por sesión (`setInterval` del JS) y `fs.watch` ≈ mismo camino.
    /// Se recorre una foto de rutas: `read_new_lines` puede dar de baja una sesión
    /// (`/exit`) y correr los índices.
    fn poll_sessions(&mut self, now: Instant) {
        let due: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| s.next_poll <= now)
            .map(|s| s.file_path.clone())
            .collect();
        for path in due {
            let Some(i) = self.session_index(&path) else { continue };
            self.sessions[i].next_poll += SESSION_POLL_INTERVAL;
            self.read_new_lines(&path);
        }
    }

    /// Lee hasta el final del `stat` (`stat.size - offset` bytes, como el
    /// `readSync` del JS) y devuelve el texto decodificado con el offset nuevo;
    /// `None` si no hubo cambios o la lectura falló (el offset no avanza).
    fn read_chunk(file_path: &str, offset: u64) -> Option<(String, u64)> {
        let (_, size) = stat(file_path)?;
        if size <= offset {
            return None;
        }
        let bytes = read_range(file_path, offset, size)?;
        let new_offset = offset + bytes.len() as u64;
        Some((String::from_utf8_lossy(&bytes).into_owned(), new_offset))
    }

    /// `readNewLines(filePath)` según el tipo de agente.
    fn read_new_lines(&mut self, file_path: &str) {
        let Some(i) = self.session_index(file_path) else { return };
        let agent = self.sessions[i].agent;
        let Some((text, new_offset)) = Self::read_chunk(file_path, self.sessions[i].offset) else { return };
        let session = &mut self.sessions[i];
        session.offset = new_offset;
        let text = std::mem::take(&mut session.line_buffer) + &text;
        let mut lines: Vec<&str> = text.split('\n').collect();
        session.line_buffer = lines.pop().unwrap_or("").to_string();
        let session_id = session.session_id.clone();
        match agent {
            Agent::Claude => {
                for line in lines {
                    if line.trim().is_empty() {
                        continue;
                    }
                    self.send_line(&session_id, line);
                    // `/exit` tiene que ser un mensaje de usuario que arranca con el tag
                    if line.contains("<command-name>/exit</command-name>") {
                        if let Ok(rec) = Js::parse(line) {
                            if claude::is_exit_record(&rec) {
                                self.end_session(file_path);
                                return;
                            }
                        }
                    }
                }
            }
            Agent::Cursor => {
                for line in lines {
                    let records = self.sessions[i].cursor_parser.parse_line(line);
                    for rec in records {
                        self.send_line(&session_id, &rec);
                    }
                }
            }
            Agent::Codex => {
                for line in lines {
                    if line.trim().is_empty() {
                        continue;
                    }
                    match codex::parse_codex_line(line) {
                        Some(records) => {
                            for rec in records {
                                self.send_line(&session_id, &rec);
                            }
                        }
                        None => break,
                    }
                }
            }
        }
    }
    /// `reportSessionContexts()`.
    fn report_session_contexts(&mut self) {
        let infos: Vec<(String, String, Agent)> = self
            .sessions
            .iter()
            .map(|s| (s.session_id.clone(), s.file_path.clone(), s.agent))
            .collect();
        for (session_id, file_path, agent) in infos {
            let ctx = match agent {
                Agent::Claude => claude::compute_claude_context(&file_path),
                Agent::Codex => codex::compute_codex_context(&file_path),
                Agent::Cursor => None,
            };
            if let Some((pct, tokens, limit)) = ctx {
                self.send(&Js::obj(vec![
                    ("type", Js::str("session-context")),
                    ("sessionId", Js::str(&session_id)),
                    ("pct", Js::num(pct)),
                    ("tokens", Js::num(tokens)),
                    ("limit", Js::num(limit)),
                ]));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn connect_errors() {
        // Solo valida que la latencia de conexión falle rápido con un host cerrado.
        assert!(connect_ws("ws://127.0.0.1:1/").is_err());
        assert!(connect_ws("wss://x/").is_err());
    }

    #[test]
    fn default_server_matches_auto_launch() {
        std::env::remove_var("PIXEL_OFFICE_SERVER");
        assert_eq!(Config::from_env(None).server_url, "ws://pixel.lab:3300/ws/report");
        assert_eq!(Config::from_env(Some("ws://x:1/ws/report".into())).server_url, "ws://x:1/ws/report");
    }

    #[test]
    fn offset_advances_exactly_by_bytes_read() {
        use std::io::Write;
        let p = std::env::temp_dir().join(format!("po-rs-race-{}.jsonl", std::process::id()));
        std::fs::write(&p, b"a\n").unwrap();
        let path = p.to_string_lossy().into_owned();
        let (text, off) = Reporter::read_chunk(&path, 0).unwrap();
        assert_eq!((text.as_str(), off), ("a\n", 2));
        std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"b\n").unwrap();
        let (text, off) = Reporter::read_chunk(&path, off).unwrap();
        assert_eq!((text.as_str(), off), ("b\n", 4));
        let _ = std::fs::remove_file(&p);
    }

    /// Server WS mínimo: acepta una conexión, graba los textos hasta el cierre y
    /// los devuelve por el canal con si hubo frame de cierre.
    fn ws_recorder() -> (String, Receiver<(Vec<String>, bool)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/ws/report", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut texts: Vec<String> = Vec::new();
            let mut close_frame = false;
            loop {
                match ws.read() {
                    Ok(Message::Text(t)) => texts.push(t.to_string()),
                    Ok(Message::Close(_)) => {
                        close_frame = true;
                        let _ = ws.flush();
                        break;
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
            let _ = tx.send((texts, close_frame));
        });
        (url, rx)
    }

    /// `Config` de prueba apuntando a un home sintético con una sesión Claude.
    fn cfg_with_session(url: &str, home: &std::path::Path) -> (Config, UsageConfig, String) {
        let proj = home.join(".claude").join("projects").join("G--tmp-proyecto");
        std::fs::create_dir_all(&proj).unwrap();
        let file = proj.join("sess.jsonl");
        std::fs::write(&file, b"{\"type\":\"user\",\"message\":{\"content\":\"hola\"}}\n").unwrap();
        let text = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let cfg = Config {
            server_url: url.into(),
            machine_id: "TEST".into(),
            claude_root: text(&home.join(".claude").join("projects")),
            cursor_root: text(&home.join(".cursor").join("projects")),
            codex_root: text(&home.join("codex")),
        };
        let usage_cfg = UsageConfig {
            api_base: String::new(),
            token_url: String::new(),
            store_path: text(&home.join("no-store.json")),
            credentials_path: text(&home.join("no-creds.json")),
        };
        (cfg, usage_cfg, text(&file))
    }

    fn tmp_home(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("po-rs-rep-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Los tests que arrancan un reporter se serializan: `start` espera al poller
    /// de /usage del reporter anterior, que es un estado por proceso.
    fn start_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap()
    }

    /// Al parar Claude Code el vigía corta el socket como el `Stop-Process -Force`
    /// del script: sin `session-end`.
    #[test]
    fn stop_on_claude_exit_sends_no_session_end() {
        let _g = start_lock();
        let home = tmp_home("stop");
        let (url, rx) = ws_recorder();
        let (cfg, usage_cfg, file) = cfg_with_session(&url, &home);
        let mut r = Reporter::start(cfg, usage_cfg, Arc::new(AtomicBool::new(false)));
        assert!(r.session_index(&file).is_some(), "la sesión se sigue tras conectar");
        r.stop();
        let (texts, close_frame) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(texts.iter().any(|t| t.contains("\"session-start\"")), "llegó el arranque: {texts:?}");
        assert!(!texts.iter().any(|t| t.contains("\"session-end\"")), "{texts:?}");
        assert!(!close_frame, "corte abrupto, sin frame de cierre");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Ctrl+C se mantiene como el SIGINT del JS: `session-end` y cierre del socket.
    #[test]
    fn ctrl_c_still_sends_session_end() {
        let _g = start_lock();
        let home = tmp_home("ctrlc");
        let (url, rx) = ws_recorder();
        let (cfg, usage_cfg, file) = cfg_with_session(&url, &home);
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut r = Reporter::start(cfg, usage_cfg, Arc::clone(&shutdown));
        assert!(r.session_index(&file).is_some());
        shutdown.store(true, Ordering::Relaxed);
        assert!(!r.tick());
        let (texts, close_frame) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(texts.iter().any(|t| t.contains("\"session-end\"")), "{texts:?}");
        assert!(close_frame, "cierre limpio del socket");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[derive(Clone, Debug)]
    struct FakeRequest {
        method: String,
        path: String,
        body: String,
    }

    /// Server OAuth/API falso en 127.0.0.1 (nada sale de la máquina): registra cada
    /// pedido y responde como Anthropic.
    struct FakeAnthropic {
        /// Demora la respuesta del primer POST al token endpoint.
        hold_first_post: Option<Duration>,
        /// Avisa cuando llegó el primer POST al token endpoint.
        posted: Option<Sender<()>>,
        /// Ante cada GET /usage manda el contenido crudo de este archivo.
        snapshot: Option<(String, Sender<String>)>,
    }

    fn fake_anthropic(o: FakeAnthropic) -> (String, Receiver<FakeRequest>) {
        use std::io::{Read, Write};
        fn read_http(stream: &mut TcpStream) -> Option<FakeRequest> {
            let mut buf = Vec::new();
            let mut byte = [0_u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).ok()?;
                buf.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&buf).into_owned();
            let mut lines = head.lines();
            let mut first = lines.next()?.split(' ');
            let method = first.next()?.to_string();
            let path = first.next()?.to_string();
            let len = lines
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = vec![0_u8; len];
            stream.read_exact(&mut body).ok()?;
            Some(FakeRequest { method, path, body: String::from_utf8_lossy(&body).into_owned() })
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut held = false;
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let Some(req) = read_http(&mut stream) else { continue };
                let _ = tx.send(req.clone());
                if req.method == "POST" && !held {
                    held = true;
                    if let Some(p) = &o.posted {
                        let _ = p.send(());
                    }
                    if let Some(d) = o.hold_first_post {
                        std::thread::sleep(d);
                    }
                }
                if req.path.ends_with("/usage") {
                    if let Some((p, tx)) = &o.snapshot {
                        let _ = tx.send(std::fs::read_to_string(p).unwrap_or_default());
                    }
                }
                let resp = match req.method.as_str() {
                    "POST" => r#"{"access_token":"AT-NEW","refresh_token":"RT-NEW","expires_in":3600}"#,
                    _ if req.path.ends_with("/usage") => r#"{"five_hour":{"utilization":10},"seven_day":{"utilization":20}}"#,
                    _ => r#"{"account":{"uuid":"U1","email":"x@y"}}"#,
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp.len(),
                    resp
                );
            }
        });
        (base, rx)
    }

    /// Store con una cuenta adoptable (sin credenciales vivas): el primer poll
    /// refresca con `RT-OLD`.
    const ADOPTABLE_STORE: &str = r#"{"accounts":[{"id":"a","label":"A","accessToken":null,"refreshToken":"RT-OLD","expiresAt":0,"independent":false}]}"#;

    fn usage_cfg_at(base: &str, home: &std::path::Path) -> (UsageConfig, String) {
        let text = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let store_path = text(&home.join("usage-accounts.json"));
        std::fs::write(&store_path, ADOPTABLE_STORE).unwrap();
        let cfg = UsageConfig {
            api_base: base.to_string(),
            token_url: format!("{base}/oauth/token"),
            store_path: store_path.clone(),
            credentials_path: text(&home.join("no-creds.json")),
        };
        (cfg, store_path)
    }

    /// Espera a que el poller haya hecho `n` lecturas de /usage.
    fn wait_usage_gets(rx: &Receiver<FakeRequest>, n: usize) -> Vec<FakeRequest> {
        let mut reqs: Vec<FakeRequest> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while reqs.iter().filter(|r| r.path.ends_with("/usage")).count() < n {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(r) => reqs.push(r),
                Err(_) => break,
            }
        }
        reqs
    }

    /// El refresh token rotado se guarda antes del `GET /usage`, no al final del poll.
    #[test]
    fn rotated_token_is_saved_before_usage_fetch() {
        let _g = start_lock();
        let home = tmp_home("save-first");
        let (tx, snap_rx) = std::sync::mpsc::channel();
        let (base, req_rx) = fake_anthropic(FakeAnthropic {
            hold_first_post: None,
            posted: None,
            snapshot: Some((home.join("usage-accounts.json").to_string_lossy().into_owned(), tx)),
        });
        let (cfg, _) = usage_cfg_at(&base, &home);
        let (rcfg, _, _) = cfg_with_session("ws://127.0.0.1:9/ws/report", &home);
        let mut r = Reporter::start(rcfg, cfg, Arc::new(AtomicBool::new(false)));
        let reqs = wait_usage_gets(&req_rx, 1);
        r.stop();
        assert!(reqs.iter().any(|r| r.method == "POST"), "hubo refresh: {reqs:?}");
        let snapshot = snap_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(snapshot.contains("\"RT-NEW\""), "store al llegar el GET /usage: {snapshot}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Dos start/stop rápidos no lanzan dos pollers: un solo refresh por token.
    #[test]
    fn quick_restart_does_not_double_refresh() {
        let _g = start_lock();
        let home = tmp_home("restart");
        let (posted_tx, posted_rx) = std::sync::mpsc::channel();
        let (base, req_rx) = fake_anthropic(FakeAnthropic {
            hold_first_post: Some(Duration::from_millis(1500)),
            posted: Some(posted_tx),
            snapshot: None,
        });
        let (ucfg, store_path) = usage_cfg_at(&base, &home);
        let (cfg, _, _) = cfg_with_session("ws://127.0.0.1:9/ws/report", &home);
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut r1 = Reporter::start(cfg.clone(), ucfg.clone(), Arc::clone(&shutdown));
        // El primer poller quedó en medio del refresh, antes de guardar.
        posted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        r1.stop();
        let mut r2 = Reporter::start(cfg, ucfg, shutdown);
        let reqs = wait_usage_gets(&req_rx, 2);
        r2.stop();
        let posts = reqs.iter().filter(|r| r.method == "POST").count();
        assert_eq!(posts, 1, "un solo refresh por token: {reqs:?}");
        assert_eq!(reqs.iter().filter(|r| r.body.contains("RT-OLD")).count(), 1, "RT-OLD se usó una sola vez");
        assert!(!reqs.iter().any(|r| r.body.contains("RT-NEW")), "la cadena rotada no se vuelve a refrescar");
        assert!(std::fs::read_to_string(&store_path).unwrap().contains("\"RT-NEW\""));
        let _ = std::fs::remove_dir_all(&home);
    }
}
