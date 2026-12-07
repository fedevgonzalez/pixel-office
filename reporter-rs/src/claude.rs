//! Parte específica de sesiones de Claude Code: nombre de carpeta, detección de
//! `/exit` y ocupación de la ventana de contexto. Espejo de `resolveFolderName`,
//! `hasExitCommand`, `readLastLines` y `computeClaudeContext` del reporter JS.

use crate::json::Js;
use crate::util::{basename, clamp01, is_dir, join, read_range, stat};

const EXIT_TAG: &str = "<command-name>/exit</command-name>";
const CLAUDE_DEFAULT_CONTEXT: f64 = 200_000.0;
const CLAUDE_1M_CONTEXT: f64 = 1_000_000.0;
const USAGE_TAIL_BYTES: u64 = 512 * 1024;
/// Líneas del final que se miran para el usage más reciente.
const CLAUDE_CONTEXT_LINES: usize = 200;

/// `resolveFolderName(hashName)`: DFS con poda sobre los guiones del hash.
pub fn resolve_folder_name(hash_name: &str) -> String {
    let sep = '\\';
    let (prefix, rest) = match drive_split(hash_name) {
        Some(x) => x,
        None => return hash_name.to_string(),
    };

    if let Some(found) = search(&prefix, rest, sep) {
        return found;
    }
    // Fallback: el prefijo de directorio válido más profundo; lo que sigue es el
    // nombre "aproximado" (proyectos movidos o borrados).
    let mut best_guess: Option<String> = None;
    deepest_prefix(&prefix, rest, sep, &mut best_guess);
    clean_fallback(&best_guess.unwrap_or_else(|| hash_name.to_string()))
}

/// Limpieza del fallback: `^Local-Sites-` y `-app-public$` (case-insensitive).
    fn clean_fallback(fallback: &str) -> String {
        const LOCAL_SITES: &str = "Local-Sites-";
        const APP_PUBLIC: &str = "-app-public";
        let out = fallback.to_string();
        // `get(..n)` / `is_char_boundary`: un corte por bytes paniquea con no-ASCII.
        let head = out.get(..LOCAL_SITES.len()).filter(|h| is_ci_equal(h, LOCAL_SITES));
        let start = if head.is_some() { LOCAL_SITES.len() } else { 0 };
        let tail = out[start..]
            .len()
            .checked_sub(APP_PUBLIC.len())
            .and_then(|n| out.get(start + n..))
            .filter(|t| is_ci_equal(t, APP_PUBLIC));
        match tail {
            Some(_) => out[start..out.len() - APP_PUBLIC.len()].to_string(),
            None => out[start..].to_string(),
        }
    }

/// `hashName.match(/^([a-zA-Z])--(.*)$/) || hashName.match(/^([a-zA-Z])-(.*)$/)`
fn drive_split(hash_name: &str) -> Option<(String, &str)> {
    let sep = '\\';
    let bytes = hash_name.as_bytes();
    let first = *bytes.first()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let rest = &hash_name[1..];
    if let Some(r) = rest.strip_prefix("--") {
        return Some((format!("{}:{sep}", first as char), r));
    }
    if let Some(r) = rest.strip_prefix('-') {
        return Some((format!("{}:{sep}", first as char), r));
    }
    None
}

fn is_ci_equal(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).all(|(x, y)| x.eq_ignore_ascii_case(&y))
}

fn search(dir: &str, remaining: &str, sep: char) -> Option<String> {
    let len = remaining.len();
    let bytes = remaining.as_bytes();
    for i in 1..=len {
        if remaining.is_char_boundary(i) {
            let is_dash = i < len && bytes[i] == b'-';
            let is_end = i == len;
            if !is_dash && !is_end {
                continue;
            }
            let component = &remaining[..i];
            let full_path = format!("{dir}{component}");
            if is_end {
                if std::path::Path::new(&full_path).exists() {
                    return Some(basename(&full_path, ""));
                }
            } else if is_dir(&full_path) {
                if let Some(found) = search(&format!("{full_path}{sep}"), &remaining[i + 1..], sep) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn deepest_prefix(dir: &str, remaining: &str, sep: char, best: &mut Option<String>) {
    let len = remaining.len();
    let bytes = remaining.as_bytes();
    for i in 1..len {
        if !remaining.is_char_boundary(i) || bytes[i] != b'-' {
            continue;
        }
        let component = &remaining[..i];
        let full_path = format!("{dir}{component}");
        if is_dir(&full_path) {
            let next = &remaining[i + 1..];
            if best.as_ref().is_none_or(|b| next.len() < b.len()) {
                *best = Some(next.to_string());
            }
            deepest_prefix(&format!("{full_path}{sep}"), next, sep, best);
        }
    }
}

/// `hasExitCommand(filePath)`: hay un `/exit` de usuario y no quedó actividad después.
pub fn has_exit_command(file_path: &str) -> bool {
    let Some(content) = crate::util::read_utf8(file_path) else {
        return false;
    };
    has_exit_command_in(&content)
}

pub fn has_exit_command_in(content: &str) -> bool {
    let mut last_exit_idx: i64 = -1;
    let mut last_activity_idx: i64 = -1;
    for (i, line) in content.split('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if line.contains(EXIT_TAG) {
            if let Ok(rec) = Js::parse(line) {
                if is_exit_record(&rec) {
                    last_exit_idx = i as i64;
                }
            }
        }
        if let Ok(rec) = Js::parse(line) {
            let t = rec.get("type");
            if t == Some(&Js::str("user")) || t == Some(&Js::str("assistant")) {
                last_activity_idx = i as i64;
            }
        }
    }
    last_exit_idx != -1 && last_exit_idx >= last_activity_idx
}

/// Registro `user` cuyo `message.content` arranca con el tag de `/exit`.
pub fn is_exit_record(rec: &Js) -> bool {
    if rec.get("type") != Some(&Js::str("user")) {
        return false;
    }
    match Js::field(rec.get("message"), "content") {
        Some(Js::Str(c)) => c.trim_start().starts_with(EXIT_TAG),
        _ => false,
    }
}

/// `readLastLines(filePath, maxLines)`: últimas líneas no vacías del tramo final.
pub fn read_last_lines(file_path: &str, max_lines: usize) -> Vec<String> {
    let Some((_, size)) = stat(file_path) else {
        return Vec::new();
    };
    let start = size.saturating_sub(USAGE_TAIL_BYTES);
    let Some(buf) = read_range(file_path, start, size) else {
        return Vec::new();
    };
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if start > 0 {
        if let Some(nl) = text.find('\n') {
            text = text[nl + 1..].to_string();
        }
    }
    let mut lines: Vec<String> = text
        .split('\n')
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    let skip = lines.len().saturating_sub(max_lines);
    lines.drain(..skip);
    lines
}

/// `computeClaudeContext(filePath)` → (pct, tokens, limit).
pub fn compute_claude_context(file_path: &str) -> Option<(f64, f64, f64)> {
    let lines = read_last_lines(file_path, CLAUDE_CONTEXT_LINES);
    let mut usage: Option<Js> = None;
    for line in lines.iter().rev() {
        let Ok(r) = Js::parse(line) else {
            continue;
        };
        if r.get("type") == Some(&Js::str("assistant")) {
            if let Some(u) = r.get("message").filter(|m| m.truthy()) {
                if let Some(u) = u.get("usage").filter(|u| u.truthy()) {
                    usage = Some(u.clone());
                    break;
                }
            }
        }
    }
    let usage = usage?;
    let total = token_sum(&usage, &["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens"]);
    if total == 0.0 || total.is_nan() {
        return None;
    }
    let limit = if total > CLAUDE_DEFAULT_CONTEXT {
        CLAUDE_1M_CONTEXT
    } else {
        CLAUDE_DEFAULT_CONTEXT
    };
    Some((clamp01(total / limit), total, limit))
}

/// `(a || 0) + (b || 0) + ...` con la coerción de JS (no-número → NaN).
fn token_sum(obj: &Js, keys: &[&str]) -> f64 {
    let mut total = 0.0;
    for k in keys {
        match obj.get(k) {
            Some(Js::Num(n)) if *n != 0.0 || n.is_nan() => total += n,
            Some(v) if v.truthy() => total += f64::NAN,
            _ => {}
        }
    }
    total
}

pub fn claude_projects_root(home: &str) -> String {
    join(&join(home, ".claude"), "projects")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("po-rs-claude-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }

    #[test]
    fn exit_is_last_action() {
        let yes = "{\"type\":\"user\",\"message\":{\"content\":\"<command-name>/exit</command-name>\"}}\n";
        let activity = "{\"type\":\"assistant\",\"message\":{\"content\":[]}}\n";
        assert!(has_exit_command_in(yes));
        assert!(has_exit_command_in(&format!("{activity}{yes}")));
        // Se puede reiniciar después del /exit: hay actividad posterior.
        assert!(!has_exit_command_in(&format!("{yes}{activity}")));
        // El tag dentro de otro contenido no cuenta.
        assert!(!has_exit_command_in("{\"type\":\"user\",\"message\":{\"content\":\"hablamos de <command-name>/exit</command-name>\"}}\n"));
        assert!(!has_exit_command_in("{\"type\":\"assistant\",\"message\":{\"content\":\"<command-name>/exit</command-name>\"}}\n"));
        assert!(!has_exit_command_in("basura\n"));
    }

    #[test]
    fn folder_name_resolves_dashes() {
        let base = tmp("folders");
        let deep = join(&join(&base, "un-proyecto"), "mas");
        std::fs::create_dir_all(&deep).unwrap();
        // El disco es un directorio real: armamos el hash desde una carpeta que existe.
        let (drive, tail) = base.split_at(2);
        let drive_letter = &drive[..1];
        let hash = format!("{drive_letter}--{}", tail.trim_start_matches('\\').replace('\\', "-"));
        let expected = basename(&base, "");
        assert_eq!(resolve_folder_name(&hash), expected);
        // Sin match exacto: fallback con el prefijo válido más profundo.
        let missing = format!("{hash}-no-existe");
        assert_eq!(resolve_folder_name(&missing), "no-existe", "fallback: lo que sigue al prefijo válido más profundo");
        // Sin letra de disco, se devuelve tal cual.
        assert_eq!(resolve_folder_name("sin-disco"), "sin-disco");
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn fallback_is_cleaned() {
        assert_eq!(clean_fallback("Local-Sites-mi-sitio"), "mi-sitio");
        assert_eq!(clean_fallback("LOCAL-SITES-mi-sitio-APP-PUBLIC"), "mi-sitio");
        assert_eq!(clean_fallback("mi-sitio-app-public"), "mi-sitio");
        assert_eq!(clean_fallback("otro"), "otro");
    }

    #[test]
    fn clean_fallback_non_ascii_no_panic() {
        assert_eq!(clean_fallback("abcdefghijké-x"), "abcdefghijké-x");
        assert_eq!(clean_fallback("é-app-publicx"), "é-app-publicx");
    }
}