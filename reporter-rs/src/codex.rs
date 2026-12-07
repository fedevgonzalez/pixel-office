//! Traducción de rollouts de Codex (JSONL propio) a registros "formato Claude".
//! Espejo de `mapCodexTool`, `parseCodexLine`, `folderFromCwd`, `readCodexCwd`,
//! `listRecentCodexRollouts` y `computeCodexContext` del reporter JS.

use crate::json::Js;
use crate::util::{clamp01, is_line_terminator, join, read_range, safe_readdir};

/// El header trae el system prompt entero: se miran solo los primeros 4KB.
const CODEX_HEADER_BYTES: u64 = 4096;
const CWD_KEY: &str = "\"cwd\"";
/// Líneas del final que se miran para el token_count.
const CODEX_CONTEXT_LINES: usize = 400;

const GENERIC_DIR_SEGMENTS: [&str; 8] = ["public", "app", "src", "dist", "build", "current", "www", "htdocs"];

/// `mapCodexTool(name, args)` → (nombre pixel-office, input).
pub fn map_codex_tool(name: &str, args: Option<&Js>) -> (String, Js) {
    let args = args.unwrap_or(&Js::Null);
    let get = |key: &str| args.get(key).filter(|v| v.truthy());
    if ["exec_command", "shell", "local_shell"].contains(&name) {
        let cmd = get("cmd")
            .or_else(|| get("command"))
            .cloned()
            .unwrap_or(Js::str(""));
        let input = if cmd.truthy() {
            Js::obj(vec![("command", Js::str(cmd.to_js_string()))])
        } else {
            Js::obj(vec![])
        };
        return ("Bash".into(), input);
    }
    if name == "apply_patch" {
        // El cuerpo del patch trae la ruta destino: sacamos la primera para la etiqueta.
        let patch = get("input").or_else(|| get("patch")).cloned().unwrap_or(Js::str(""));
        let input = match &patch {
            Js::Str(p) => match first_patch_file(p) {
                Some(f) => Js::obj(vec![("file_path", Js::str(f.trim()))]),
                None => Js::obj(vec![]),
            },
            _ => Js::obj(vec![]),
        };
        return ("Edit".into(), input);
    }
    if name == "read_file" {
        let fp = get("path").or_else(|| get("file_path")).cloned().unwrap_or(Js::str(""));
        return ("Read".into(), Js::obj(vec![("file_path", fp)]));
    }
    if name == "write_file" {
        let fp = get("path").or_else(|| get("file_path")).cloned().unwrap_or(Js::str(""));
        return ("Write".into(), Js::obj(vec![("file_path", fp)]));
    }
    // Browser/MCP y el resto: pasan tal cual; el server muestra "Using <name>".
    let input = if args.is_object() { args.clone() } else { Js::obj(vec![]) };
    (name.to_string(), input)
}

/// `/\*\*\* (?:Update|Add|Delete) File: (.+)/` (sin flag `g`: primer match).
fn first_patch_file(patch: &str) -> Option<String> {
    const PREFIXES: [&str; 3] = ["*** Update File: ", "*** Add File: ", "*** Delete File: "];
    for i in 0..patch.len() {
        if !patch.is_char_boundary(i) {
            continue;
        }
        for p in PREFIXES {
            if let Some(rest) = patch[i..].strip_prefix(p) {
                let end = rest.find(is_line_terminator).unwrap_or(rest.len());
                if end > 0 {
                    return Some(rest[..end].to_string());
                }
            }
        }
    }
    None
}

/// `parseCodexLine(lineStr)`: `None` equivale al TypeError de JS con `null`
/// (el llamador descarta el resto de la lectura).
pub fn parse_codex_line(line: &str) -> Option<Vec<String>> {
    // JSON inválido se ignora (catch); `null` tira TypeError en JS (`r.type`).
    let Ok(r) = Js::parse(line) else {
        return Some(Vec::new());
    };
    if r == Js::Null {
        return None;
    }
    Some(parse_codex_record(&r))
}

pub fn parse_codex_record(r: &Js) -> Vec<String> {
    let mut out = Vec::new();
    let t = r.get("type");
    let p = r.get("payload").filter(|p| p.truthy()).cloned().unwrap_or(Js::obj(vec![]));
    let ptype = |s: &str| p.get("type") == Some(&Js::str(s));
    let call_id = p.get("call_id").filter(|c| c.truthy());
    if t == Some(&Js::str("response_item")) && ptype("function_call") {
        if let Some(call_id) = call_id {
            let args = match p.get("arguments").filter(|a| a.truthy()) {
                Some(Js::Str(a)) => Js::parse(a).unwrap_or_else(|_| Js::obj(vec![])),
                Some(_) => Js::obj(vec![]),
                None => Js::obj(vec![]),
            };
            let name = p.get("name").filter(|n| n.truthy()).map(Js::to_js_string).unwrap_or_default();
            let (name, input) = map_codex_tool(&name, Some(&args));
            out.push(
                Js::obj(vec![
                    ("type", Js::str("assistant")),
                    (
                        "message",
                        Js::obj(vec![(
                            "content",
                            Js::Arr(vec![Js::obj(vec![
                                ("type", Js::str("tool_use")),
                                ("id", call_id.clone()),
                                ("name", Js::str(name)),
                                ("input", input),
                            ])]),
                        )]),
                    ),
                ])
                .stringify(),
            );
        }
    } else if t == Some(&Js::str("response_item")) && ptype("function_call_output") {
        if let Some(call_id) = call_id {
            out.push(
                Js::obj(vec![
                    ("type", Js::str("user")),
                    (
                        "message",
                        Js::obj(vec![(
                            "content",
                            Js::Arr(vec![Js::obj(vec![
                                ("type", Js::str("tool_result")),
                                ("tool_use_id", call_id.clone()),
                            ])]),
                        )]),
                    ),
                ])
                .stringify(),
            );
        }
    } else if t == Some(&Js::str("event_msg")) && ptype("task_complete") {
        out.push(Js::obj(vec![("type", Js::str("system")), ("subtype", Js::str("turn_duration"))]).stringify());
    }
    out
}

/// `folderFromCwd(cwd)`: último segmento no genérico.
pub fn folder_from_cwd(cwd: &str) -> String {
    let mut segs: Vec<&str> = cwd.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    while segs.len() > 1 {
        let last = segs[segs.len() - 1].to_ascii_lowercase();
        if GENERIC_DIR_SEGMENTS.contains(&last.as_str()) {
            segs.pop();
        } else {
            break;
        }
    }
    segs.last().map(|s| s.to_string()).unwrap_or_default()
}

/// `readCodexCwd(filePath)`: regex del `"cwd"` en los primeros 4KB del header.
pub fn read_codex_cwd(file_path: &str) -> String {
    let Some(buf) = read_range(file_path, 0, CODEX_HEADER_BYTES) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&buf);
    extract_cwd(&text).unwrap_or_default()
}

fn extract_cwd(text: &str) -> Option<String> {
    let mut from = 0;
    while let Some(i) = text[from..].find(CWD_KEY) {
        let i = from + i;
        let mut j = i + CWD_KEY.len();
        let rest = &text[j..];
        let ws = rest.char_indices().find(|(_, c)| !crate::util::is_regex_space(*c)).map(|(k, _)| k).unwrap_or(rest.len());
        j += ws;
        let Some(after) = text[j..].strip_prefix(':') else {
            from = i + CWD_KEY.len();
            continue;
        };
        let ws = after.char_indices().find(|(_, c)| !crate::util::is_regex_space(*c)).map(|(k, _)| k).unwrap_or(after.len());
        let Some(after) = after[ws..].strip_prefix('"') else {
            from = i + CWD_KEY.len();
            continue;
        };
        // `((?:\\.|[^"\\])*)"`: pares `\x` (x sin terminador de línea) o char suelto.
        let mut raw = String::new();
        let mut it = after.chars().peekable();
        loop {
            match it.peek().copied() {
                None => return None,
                Some('"') => return Some(unescape_cwd(&raw)),
                Some('\\') => {
                    it.next();
                    raw.push('\\');
                    match it.next() {
                        Some(e) if !is_line_terminator(e) => raw.push(e),
                        _ => return None,
                    }
                }
                Some(c) => {
                    it.next();
                    raw.push(c);
                }
            }
        }
    }
    None
}

/// `.replace(/\\(["\\/bfnrt])/g, …)`
fn unescape_cwd(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut it = raw.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.peek().copied() {
                Some(e @ ('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't')) => {
                    it.next();
                    out.push(match e {
                        'b' => '\u{8}',
                        'f' => '\u{c}',
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        other => other,
                    });
                }
                _ => out.push(c),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `Date.parse("YYYY-MM-DDT23:59:59")` en hora local, en ms.
fn day_end_ms(y: &str, mo: &str, d: &str) -> Option<i64> {
    use chrono::{Local, NaiveDate};
    use chrono::TimeZone;
    let date = NaiveDate::from_ymd_opt(y.parse().ok()?, mo.parse().ok()?, d.parse().ok()?)?;
    let dt = date.and_hms_opt(23, 59, 59)?;
    let local: chrono::DateTime<Local> = match Local.from_local_datetime(&dt) {
        chrono::LocalResult::Single(v) => v,
        chrono::LocalResult::Ambiguous(v, _) => v,
        chrono::LocalResult::None => return None,
    };
    Some(local.timestamp_millis())
}

/// `listRecentCodexRollouts(withinMs)`: recorre solo las carpetas de día que
/// pueden caer en la ventana (Codex nunca poda sesiones).
pub fn list_recent_codex_rollouts(root: &str, within_ms: i64, now: i64) -> Vec<String> {
    let mut out = Vec::new();
    let cutoff = now - within_ms;
    for y in safe_readdir(root) {
        if y.len() != 4 || !y.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let yp = join(root, &y);
        for mo in safe_readdir(&yp) {
            if mo.len() != 2 || !mo.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let mp = join(&yp, &mo);
            for d in safe_readdir(&mp) {
                if d.len() != 2 || !d.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                // Saltea carpetas de día que terminaron antes del corte.
                if let Some(day_end) = day_end_ms(&y, &mo, &d) {
                    if day_end < cutoff {
                        continue;
                    }
                }
                let dp = join(&mp, &d);
                for f in safe_readdir(&dp) {
                    if f.starts_with("rollout-") && f.ends_with(".jsonl") {
                        out.push(join(&dp, &f));
                    }
                }
            }
        }
    }
    out
}

/// `computeCodexContext(filePath)` → (pct, tokens, limit).
pub fn compute_codex_context(file_path: &str) -> Option<(f64, f64, f64)> {
    let lines = crate::claude::read_last_lines(file_path, CODEX_CONTEXT_LINES);
    let mut info: Option<Js> = None;
    for line in lines.iter().rev() {
        let Ok(r) = Js::parse(line) else {
            continue;
        };
        if r.get("type") == Some(&Js::str("event_msg")) {
            if let Some(p) = r.get("payload") {
                if p.get("type") == Some(&Js::str("token_count")) {
                    if let Some(i) = p.get("info").filter(|i| i.truthy()) {
                        info = Some(i.clone());
                        break;
                    }
                }
            }
        }
    }
    let info = info?;
    let total = info
        .get("last_token_usage")
        .filter(|u| u.truthy())
        .and_then(|u| u.get("total_tokens"))
        .filter(|t| t.truthy());
    let limit = info.get("model_context_window").filter(|l| l.truthy());
    let (Js::Num(total), Js::Num(limit)) = (total?, limit?) else {
        return None;
    };
    Some((clamp01(total / limit), *total, *limit))
}

pub fn codex_sessions_root(home: &str) -> String {
    join(&join(home, ".codex"), "sessions")
}

pub fn cursor_projects_root(home: &str) -> String {
    join(&join(home, ".cursor"), "projects")
}

/// sessionId de Cursor/Codex: `<agentType>-<basename sin ext>` se arma en
/// `reporter::start_session`.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::stat;

    fn line(s: &str) -> String {
        parse_codex_line(s).unwrap().join("\n")
    }

    #[test]
    fn codex_records_translate() {
        assert_eq!(
            line(r#"{"timestamp":"t","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\",\"-la\"]}","call_id":"c1"}}"#),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Bash","input":{"command":"ls,-la"}}]}}"#
        );
        assert_eq!(
            line(r#"{"type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"cargo test\"}","call_id":"c2"}}"#),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"c2","name":"Bash","input":{"command":"cargo test"}}]}}"#
        );
        assert_eq!(
            line(r#"{"type":"response_item","payload":{"type":"function_call","name":"apply_patch","arguments":"{\"input\":\"*** Begin Patch\\n*** Update File: a/b.rs\\n@@\"}","call_id":"c3"}}"#),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"c3","name":"Edit","input":{"file_path":"a/b.rs"}}]}}"#
        );
        assert_eq!(
            line(r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#),
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"c1"}]}}"#
        );
        assert_eq!(
            line(r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#),
            r#"{"type":"system","subtype":"turn_duration"}"#
        );
        // Sin call_id no se traduce; agent_message y reasoning se ignoran.
        assert_eq!(line(r#"{"type":"response_item","payload":{"type":"function_call","name":"x"}}"#), "");
        assert_eq!(line(r#"{"type":"event_msg","payload":{"type":"agent_message","message":"hola"}}"#), "");
        assert_eq!(line("no json"), "");
        // Passthrough de herramientas MCP.
        assert_eq!(
            line(r#"{"type":"response_item","payload":{"type":"function_call","name":"browser","arguments":"{\"url\":\"x\",\"z\":1,\"a\":null}","call_id":"c9"}}"#),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"c9","name":"browser","input":{"url":"x","z":1,"a":null}}]}}"#
        );
    }

    #[test]
    fn folder_from_cwd_strips_generic() {
        assert_eq!(folder_from_cwd(r"C:\Users\x\Local Sites\aprende\app\public"), "aprende");
        assert_eq!(folder_from_cwd("/home/x/proj/src"), "proj");
        assert_eq!(folder_from_cwd("/home/x/src"), "x", "queda un solo segmento: no se desaplica");
        assert_eq!(folder_from_cwd(""), "");
    }

    #[test]
    fn cwd_regex() {
        let text = format!("{}{}", "x".repeat(10), r#""cwd":"G:\\GitHub\\hq","origin":"codex_cli_rs""#);
        assert_eq!(extract_cwd(&text).as_deref(), Some(r"G:\GitHub\hq"));
        assert_eq!(extract_cwd(r#"{ "cwd" : "a/b" }"#).as_deref(), Some("a/b"));
        assert_eq!(extract_cwd(r#"{"cwd":"line\nbreak"}"#).as_deref(), Some("line\nbreak"));
        assert_eq!(extract_cwd(r#"{"cwd":"bad\q"}"#).as_deref(), Some(r"bad\q"));
        assert_eq!(extract_cwd(r#"{"cwd":"unterminated"#), None);
        assert_eq!(extract_cwd(r#"{"other":1}"#), None);
    }
    #[test]
    fn context_math() {
        assert_eq!(clamp01(50.0 / 100.0), 0.5);
        assert!(stat(".").is_some());
    }
}
