//! Parser de transcripts de Cursor: texto plano → registros JSONL "formato Claude".
//! Espejo de `createCursorParser` / `normalizeCursorTool` / `flushPendingCursorTool`
//! / `parseCursorLine` del reporter JS.

use std::collections::VecDeque;

use crate::json::Js;
use crate::util::{is_line_terminator, is_regex_space, is_regex_word};

#[derive(Debug, Default)]
pub struct CursorParser {
    tool_id_counter: u64,
    /// FIFO para casar resultados con llamadas: (id, name).
    active_tool_queue: VecDeque<(String, String)>,
    /// Llamada que se está acumulando: (name, params).
    pending_tool_call: Option<(String, Vec<(String, Js)>)>,
    in_assistant: bool,
    had_text_only: bool,
}

fn text_record(text: &str) -> String {
    Js::obj(vec![
        ("type", Js::str("assistant")),
        (
            "message",
            Js::obj(vec![(
                "content",
                Js::Arr(vec![Js::obj(vec![
                    ("type", Js::str("text")),
                    ("text", Js::str(text)),
                ])]),
            )]),
        ),
    ])
    .stringify()
}

fn tool_use_record(id: &str, name: &str, input: Js) -> String {
    Js::obj(vec![
        ("type", Js::str("assistant")),
        (
            "message",
            Js::obj(vec![(
                "content",
                Js::Arr(vec![Js::obj(vec![
                    ("type", Js::str("tool_use")),
                    ("id", Js::str(id)),
                    ("name", Js::str(name)),
                    ("input", input),
                ])]),
            )]),
        ),
    ])
    .stringify()
}

fn tool_result_record(id: &str) -> String {
    Js::obj(vec![
        ("type", Js::str("user")),
        (
            "message",
            Js::obj(vec![(
                "content",
                Js::Arr(vec![Js::obj(vec![
                    ("type", Js::str("tool_result")),
                    ("tool_use_id", Js::str(id)),
                ])]),
            )]),
        ),
    ])
    .stringify()
}

fn normalize_cursor_tool(name: &str, params: &[(String, Js)]) -> (String, Js) {
    let mut input = Js::Obj(params.to_vec());
    let get = |key: &str| params.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    if name == "Shell" {
        if let Some(command) = get("command").filter(|v| v.truthy()) {
            return ("Bash".into(), Js::obj(vec![("command", command.clone())]));
        }
    }
    if ["Read", "Write", "StrReplace", "Delete"].contains(&name) {
        if let Some(path) = get("path").filter(|v| v.truthy()) {
            input.set("file_path", path.clone());
        }
    }
    (name.to_string(), input)
}

impl CursorParser {
    /// `flushPendingCursorTool`: la llamada pendiente (si hay) se emite como tool_use.
    pub fn flush_pending(&mut self) -> Vec<String> {
        let Some((name, params)) = self.pending_tool_call.take() else {
            return Vec::new();
        };
        let id = format!("ct-{}", self.tool_id_counter);
        self.tool_id_counter += 1;
        let (tool_name, input) = normalize_cursor_tool(&name, &params);
        self.active_tool_queue.push_back((id.clone(), name));
        self.had_text_only = false;
        vec![tool_use_record(&id, &tool_name, input)]
    }

    /// `parseCursorLine`: devuelve los registros sintéticos que genera la línea.
    pub fn parse_line(&mut self, line: &str) -> Vec<String> {
        let mut records = Vec::new();

        if line == "user:" {
            records.extend(self.flush_pending());
            self.in_assistant = false;
            self.had_text_only = false;
            return records;
        }

        if line == "assistant:" {
            records.extend(self.flush_pending());
            self.in_assistant = true;
            self.had_text_only = false;
            return records;
        }

        if let Some(name) = tagged(line, "[Tool call] ") {
            records.extend(self.flush_pending());
            self.pending_tool_call = Some((name.trim().to_string(), Vec::new()));
            self.in_assistant = true;
            return records;
        }

        if self.pending_tool_call.is_some() {
            if let Some((key, value)) = param(line) {
                self.pending_tool_call
                    .as_mut()
                    .expect("checked above")
                    .1
                    .push((key, value));
                return records;
            }
            records.extend(self.flush_pending());
        }

        if tagged(line, "[Tool result] ").is_some() {
            records.extend(self.flush_pending());
            if let Some((id, _)) = self.active_tool_queue.pop_front() {
                records.push(tool_result_record(&id));
            }
            return records;
        }

        if line.starts_with("[Thinking]") {
            return records;
        }

        if self.in_assistant && !line.trim().is_empty() && !self.had_text_only {
            self.had_text_only = true;
            records.push(text_record(line.trim()));
        }

        records
    }
}

/// `^<prefix>(.+)$`: el resto de la línea, sin terminadores de línea.
fn tagged<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(prefix)?;
    if rest.is_empty() || rest.contains(is_line_terminator) {
        return None;
    }
    Some(rest)
}

/// `^  (\w[\w_]*):\s*(.*)$`
fn param(line: &str) -> Option<(String, Js)> {
    let rest = line.strip_prefix("  ")?;
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if !is_regex_word(first) {
        return None;
    }
    let mut end = first.len_utf8();
    for (i, c) in chars {
        if !is_regex_word(c) {
            break;
        }
        end = i + c.len_utf8();
    }
    let after = &rest[end..];
    let value = after.strip_prefix(':')?;
    let value = value.trim_start_matches(is_regex_space);
    if value.contains(is_line_terminator) {
        return None;
    }
    Some((rest[..end].to_string(), Js::str(value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: &[&str]) -> Vec<String> {
        let mut p = CursorParser::default();
        let mut out = Vec::new();
        for l in lines {
            out.extend(p.parse_line(l));
        }
        out.extend(p.flush_pending());
        out
    }

    // Esperados verificados contra las funciones reales del reporter JS
    // (`expected-js.js` en la carpeta de paridad).
    #[test]
    fn dialogue_translates_to_claude_records() {
        let out = run(&[
            "user:",
            "arreglá el bug",
            "assistant:",
            "Voy a leer el archivo",
            "otra línea de texto se ignora",
            "[Thinking] hmm",
            "[Tool call] Read",
            "  path: C:\\x\\a.ts",
            "[Tool result] Read",
            "[Tool call] Shell",
            "  command: cargo test",
            "[Tool result] Shell",
            "[Tool call] Write",
            "  path: C:\\x\\b.ts",
            "  content: hola",
            "user:",
            "gracias",
        ]);
        assert_eq!(
            out,
            vec![
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Voy a leer el archivo"}]}}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"ct-0","name":"Read","input":{"path":"C:\\x\\a.ts","file_path":"C:\\x\\a.ts"}}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"ct-0"}]}}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"ct-1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"ct-1"}]}}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"ct-2","name":"Write","input":{"path":"C:\\x\\b.ts","content":"hola","file_path":"C:\\x\\b.ts"}}]}}"#,
            ]
        );
    }

    #[test]
    fn pending_tool_flushes_on_non_param_line() {
        let out = run(&["assistant:", "[Tool call] Search", "texto suelto", "user:"]);
        assert_eq!(
            out,
            vec![
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"ct-0","name":"Search","input":{}}]}}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"texto suelto"}]}}"#,
            ]
        );
    }

    #[test]
    fn result_without_call_is_ignored() {
        assert!(run(&["[Tool result] Read"]).is_empty());
        assert!(run(&["[Thinking] x"]).is_empty());
    }
}
