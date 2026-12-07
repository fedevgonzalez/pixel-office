//! Helpers compartidos que replican la semántica de Node (`fs`, `path`, `os`).

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCAN_INTERVAL_MS: u64 = 5000;
pub const RECONNECT_DELAY_MS: u64 = 5000;
pub const AUTO_DETECT_MAX_AGE_MS: i64 = 8 * 60 * 60 * 1000;
pub const IDLE_TIMEOUT_MS: i64 = 30 * 60 * 1000;

/// `Date.now()`.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `os.homedir()` en Windows: `USERPROFILE`, si no `HOMEDRIVE` + `HOMEPATH`.
pub fn home_dir() -> String {
    if let Some(p) = std::env::var_os("USERPROFILE") {
        if !p.is_empty() {
            return p.to_string_lossy().into_owned();
        }
    }
    let drive = std::env::var("HOMEDRIVE").unwrap_or_default();
    let path = std::env::var("HOMEPATH").unwrap_or_default();
    if !drive.is_empty() && !path.is_empty() {
        return format!("{drive}{path}");
    }
    String::new()
}

/// `os.hostname()`: en Windows es el nombre DNS del equipo (=`COMPUTERNAME`).
pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}
/// `encodeURIComponent()`: sin escapar `A-Z a-z 0-9 - _ . ! ~ * ' ( )`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b);
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `path.join` para dos segmentos con separador `\`.
pub fn join(a: &str, b: &str) -> String {
    if a.is_empty() {
        return b.to_string();
    }
    if a.ends_with('\\') {
        format!("{a}{b}")
    } else {
        format!("{a}\\{b}")
    }
}

/// `path.dirname` de Windows: todo hasta el último separador (sin normalizar).
pub fn dirname(p: &str) -> String {
    match p.rfind(['\\', '/']) {
        Some(i) if i > 0 => p[..i].to_string(),
        Some(_) => "\\".to_string(),
        None => String::new(),
    }
}

/// `path.basename(p, ext)`.
pub fn basename(p: &str, ext: &str) -> String {
    let mut base = match p.rfind(['\\', '/']) {
        Some(i) => p[i + 1..].to_string(),
        None => p.to_string(),
    };
    while base.ends_with('\\') {
        base.pop();
    }
    if !ext.is_empty() && base.ends_with(ext) {
        base.truncate(base.len() - ext.len());
    }
    base
}

/// `path.extname(p)` (sufijo con punto, o vacío).
pub fn extname(p: &str) -> String {
    let base = basename(p, "");
    match base.rfind('.') {
        Some(i) if i > 0 => base[i..].to_string(),
        _ => String::new(),
    }
}

/// `fs.readFileSync(p, 'utf-8')`: bytes inválidos → U+FFFD, como `Buffer.toString`.
pub fn read_utf8(path: &str) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// `fs.readFileSync(p, 'utf-8')` + `Buffer.byteLength(content)`: el offset con
/// el que el reporter JS arranca a seguir un archivo (re-codifica el texto ya
/// decodificado; con bytes inválidos difiere del tamaño real, igual que en JS).
pub fn read_utf8_with_len(path: &str) -> Option<(String, usize)> {
    let content = read_utf8(path)?;
    let len = content.len();
    Some((content, len))
}

/// `fs.readFileSync(p)` acotado a `[start, end)`: nunca lee más allá de `end`,
/// así que lo que se agregue durante la lectura queda para el próximo poll.
pub fn read_range(path: &str, start: u64, end: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((end - start) as usize);
    f.take(end - start).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// `fs.statSync(p)`: (mtimeMs, size).
pub fn stat(path: &str) -> Option<(f64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let t = meta.modified().ok()?;
    Some((mtime_of(&t), meta.len()))
}

/// Igual que Node: `(sec * 1000) + (nsec / 1e6)`, sin redondear.
fn mtime_of(t: &SystemTime) -> f64 {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_secs() as f64) * 1000.0 + (d.subsec_nanos() as f64) / 1e6
}

/// `fs.statSync(p).isDirectory()` (sigue symlinks, como `statSync`).
pub fn is_dir(path: &str) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

/// `fs.readdirSync(dir)` en el orden de `FindNextFile` (el mismo que Node), o
/// None si el directorio no se puede leer.
pub fn readdir(dir: &str) -> Option<Vec<String>> {
    let rd = fs::read_dir(dir).ok()?;
    Some(
        rd.flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
    )
}

/// `safeReaddir(dir)`: igual que arriba pero `[]` si falla.
pub fn safe_readdir(dir: &str) -> Vec<String> {
    readdir(dir).unwrap_or_default()
}

/// `\s` de las regex de JS.
pub fn is_regex_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{b}'
            | '\u{c}'
            | '\r'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    ) || ('\u{2000}'..='\u{200a}').contains(&c)
}

/// `\w` de las regex de JS.
pub fn is_regex_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Terminadores de línea para `.` y `$` en regex de JS sin flag `m`.
pub fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// `Math.round()` de JS: medio hacia arriba (hacia +∞).
pub fn math_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

/// `Math.max(0, Math.min(1, x))`.
pub fn clamp01(x: f64) -> f64 {
    x.clamp(0.0, 1.0)
}

/// Log con el prefijo de hora del reporter JS (`new Date().toLocaleTimeString()`).
pub fn log(msg: &str) {
    println!("[{}] {}", chrono::Local::now().format("%H:%M:%S"), msg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_uri_component_matches_js() {
        assert_eq!(encode_uri_component("DESKTOP-ABC"), "DESKTOP-ABC");
        assert_eq!(encode_uri_component("a b+c/d"), "a%20b%2Bc%2Fd");
        assert_eq!(encode_uri_component("-_.!~*'()"), "-_.!~*'()");
        assert_eq!(encode_uri_component("ñ"), "%C3%B1");
    }

    #[test]
    fn path_helpers_match_node() {
        assert_eq!(dirname(r"G:\x\y\z.jsonl"), r"G:\x\y");
        assert_eq!(basename(r"G:\x\y\z.jsonl", ".jsonl"), "z");
        assert_eq!(basename(r"G:\x\y\z.JSONL", ".jsonl"), "z.JSONL");
        assert_eq!(basename(r"G:\x\y\z.JSONL", ".JSONL"), "z");
        assert_eq!(extname(r"a\b\c.txt"), ".txt");
        assert_eq!(extname(r"a\b\c"), "");
    }

    #[test]
    fn js_rounding() {
        assert_eq!(math_round(0.5), 1.0);
        assert_eq!(math_round(2.5), 3.0);
        assert_eq!(math_round(-0.5), -0.0);
        assert_eq!(math_round(13.37), 13.0);
        assert_eq!(clamp01(-1.0), 0.0);
        assert_eq!(clamp01(2.0), 1.0);
    }
}
