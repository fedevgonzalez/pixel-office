//! Valor JSON con la semántica de JavaScript (V8): claves en orden de
//! inserción, números siempre double y `JSON.stringify` byte a byte.

use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub enum Js {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Js>),
    Obj(Vec<(String, Js)>),
}

impl Js {
    pub fn str(s: impl Into<String>) -> Js {
        Js::Str(s.into())
    }

    pub fn num(n: impl Into<f64>) -> Js {
        Js::Num(n.into())
    }

    pub fn obj(fields: Vec<(&str, Js)>) -> Js {
        Js::Obj(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    /// `JSON.parse(text)`: Err si el texto no es JSON válido.
    pub fn parse(text: &str) -> Result<Js, serde_json::Error> {
        let v: Value = serde_json::from_str(text)?;
        Ok(from_serde(&v))
    }

    /// `JSON.stringify(v)`.
    pub fn stringify(&self) -> String {
        let mut out = String::new();
        write_value(&mut out, self, 0, None);
        out
    }

    /// `JSON.stringify(v, null, gap)`.
    pub fn stringify_pretty(&self, gap: usize) -> String {
        let mut out = String::new();
        write_value(&mut out, self, 0, Some(gap));
        out
    }

    /// Coerción a booleano (`!!v`).
    pub fn truthy(&self) -> bool {
        match self {
            Js::Null => false,
            Js::Bool(b) => *b,
            Js::Num(n) => *n != 0.0 && !n.is_nan(),
            Js::Str(s) => !s.is_empty(),
            Js::Arr(_) | Js::Obj(_) => true,
        }
    }

    /// Como `get` pero con acceso mutable al valor.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Js> {
        match self {
            Js::Obj(fields) => fields.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// `v.k` sobre un objeto; en cualquier otro caso `undefined` (None).
    pub fn get(&self, key: &str) -> Option<&Js> {
        match self {
            Js::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// `v?.k` con `v` ausente: None o Null propagan None.
    pub fn field<'a>(value: Option<&'a Js>, key: &str) -> Option<&'a Js> {
        match value {
            Some(v @ Js::Obj(_)) => v.get(key),
            _ => None,
        }
    }

    /// `typeof v === 'object'` para valores no null (arrays incluidos).
    pub fn is_object(&self) -> bool {
        matches!(self, Js::Arr(_) | Js::Obj(_))
    }

    /// `String(v)`.
    pub fn to_js_string(&self) -> String {
        match self {
            Js::Null => "null".into(),
            Js::Bool(b) => b.to_string(),
            Js::Num(n) => num_to_string(*n),
            Js::Str(s) => s.clone(),
            Js::Arr(items) => items
                .iter()
                .map(|i| match i {
                    Js::Null => String::new(),
                    other => other.to_js_string(),
                })
                .collect::<Vec<_>>()
                .join(","),
            Js::Obj(_) => "[object Object]".into(),
        }
    }

    /// `obj.k = v`: reemplaza en el lugar si la clave existe, si no la agrega al final.
    pub fn set(&mut self, key: &str, value: Js) {
        if let Js::Obj(fields) = self {
            match fields.iter_mut().find(|(k, _)| k == key) {
                Some((_, v)) => *v = value,
                None => fields.push((key.to_string(), value)),
            }
        }
    }
}

fn from_serde(v: &Value) -> Js {
    match v {
        Value::Null => Js::Null,
        Value::Bool(b) => Js::Bool(*b),
        Value::Number(n) => Js::Num(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => Js::Str(s.clone()),
        Value::Array(items) => Js::Arr(items.iter().map(from_serde).collect()),
        Value::Object(map) => {
            Js::Obj(map.iter().map(|(k, v)| (k.clone(), from_serde(v))).collect())
        }
    }
}

/// `Number.prototype.toString()` de V8: dígitos más cortos que roundtrippean,
/// notación decimal entre 1e-6 y 1e21, exponente fuera de ese rango.
pub fn num_to_string(x: f64) -> String {
    if !x.is_finite() {
        // NaN e Infinity no son JSON: JSON.stringify los escribe como null.
        return "null".into();
    }
    if x == 0.0 {
        return "0".into();
    }
    let neg = x < 0.0;
    let a = x.abs();
    let body = if a.fract() == 0.0 && a < 1e21 {
        format!("{a:.0}")
    } else {
        // Rust ya emite los dígitos más cortos; solo hay que reacomodar el punto.
        let s = format!("{a:?}");
        let (mant, exp) = match s.find(['e', 'E']) {
            Some(i) => (s[..i].to_string(), s[i + 1..].parse::<i32>().unwrap_or(0)),
            None => (s.clone(), 0),
        };
        let (int_part, frac_part) = match mant.find('.') {
            Some(i) => (mant[..i].to_string(), mant[i + 1..].to_string()),
            None => (mant.clone(), String::new()),
        };
        let all: String = int_part.clone() + &frac_part;
        let digits = all.trim_start_matches('0');
        // value = 0.<digits> * 10^k
        let k = int_part.len() as i32 - (all.len() - digits.len()) as i32 + exp;
        render_digits(digits, k)
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

fn render_digits(digits: &str, k: i32) -> String {
    let ds: Vec<char> = digits.chars().collect();
    let n = ds.len() as i32;
    if (1..=21).contains(&k) && k >= n {
        ds.iter().collect()
    } else if (1..=21).contains(&k) {
        let mut s: String = ds[..k as usize].iter().collect();
        s.push('.');
        s.extend(ds[k as usize..].iter());
        s
    } else if k > -6 && k <= 0 {
        let mut s = String::from("0.");
        for _ in 0..(-k) {
            s.push('0');
        }
        s.extend(ds.iter());
        s
    } else {
        let mut s: String = ds[0].to_string();
        if n > 1 {
            s.push('.');
            s.extend(ds[1..].iter());
        }
        s.push('e');
        let e = k - 1;
        if e >= 0 {
            s.push('+');
        }
        s.push_str(&e.to_string());
        s
    }
}

fn indent(out: &mut String, depth: usize, gap: Option<usize>) {
    if let Some(g) = gap {
        out.push('\n');
        for _ in 0..depth * g {
            out.push(' ');
        }
    }
}

fn write_value(out: &mut String, v: &Js, depth: usize, gap: Option<usize>) {
    match v {
        Js::Null => out.push_str("null"),
        Js::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Js::Num(n) => out.push_str(&num_to_string(*n)),
        Js::Str(s) => write_string(out, s),
        Js::Arr(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                indent(out, depth + 1, gap);
                write_value(out, item, depth + 1, gap);
            }
            if !items.is_empty() {
                indent(out, depth, gap);
            }
            out.push(']');
        }
        Js::Obj(fields) => {
            out.push('{');
            for (i, (k, v)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                indent(out, depth + 1, gap);
                write_string(out, k);
                out.push(':');
                if gap.is_some() {
                    out.push(' ');
                }
                write_value(out, v, depth + 1, gap);
            }
            if !fields.is_empty() {
                indent(out, depth, gap);
            }
            out.push('}');
        }
    }
}

fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_follow_v8() {
        assert_eq!(num_to_string(1.0), "1");
        assert_eq!(num_to_string(-0.0), "0");
        assert_eq!(num_to_string(12345.0 / 200000.0), "0.061725");
        assert_eq!(num_to_string(0.5), "0.5");
        assert_eq!(num_to_string(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(num_to_string(1e21), "1e+21");
        assert_eq!(num_to_string(1e-7), "1e-7");
        assert_eq!(num_to_string(1.5e-7), "1.5e-7");
        assert_eq!(num_to_string(5e-6), "0.000005");
        assert_eq!(num_to_string(1e20), "100000000000000000000");
        assert_eq!(num_to_string(f64::NAN), "null");
    }

    #[test]
    fn stringify_escapes_like_v8() {
        let v = Js::parse(r#"{"b":"x\"y\\z\n\u001f\u00e9/","a":[1,2.5,true,null]}"#).unwrap();
        assert_eq!(v.stringify(), r#"{"b":"x\"y\\z\n\u001fé/","a":[1,2.5,true,null]}"#);
        // 1.0 y 1e2 se imprimen como enteros, como en JS.
        assert_eq!(Js::parse("[1.0,1e2,-0]").unwrap().stringify(), "[1,100,0]");
        // Claves duplicadas: gana la última en la posición de la primera.
        assert_eq!(
            Js::parse(r#"{"a":1,"b":2,"a":3}"#).unwrap().stringify(),
            r#"{"a":3,"b":2}"#
        );
    }

    #[test]
    fn pretty_print_matches_json_stringify_gap2() {
        let v = Js::obj(vec![
            ("accounts", Js::Arr(vec![Js::obj(vec![("id", Js::str("x")), ("n", Js::num(1.5))])])),
            ("empty", Js::Arr(vec![])),
            ("o", Js::obj(vec![])),
        ]);
        assert_eq!(
            v.stringify_pretty(2),
            "{\n  \"accounts\": [\n    {\n      \"id\": \"x\",\n      \"n\": 1.5\n    }\n  ],\n  \"empty\": [],\n  \"o\": {}\n}"
        );
        assert_eq!(Js::obj(vec![]).stringify_pretty(2), "{}");
    }

    #[test]
    fn js_semantics() {
        let v = Js::parse(r#"{"a":{"b":"c"},"cmd":5,"arr":[1,"x",null]}"#).unwrap();
        assert_eq!(Js::field(v.get("a"), "b"), Some(&Js::str("c")));
        assert_eq!(Js::field(v.get("zz"), "b"), None);
        assert_eq!(Js::field(Some(&Js::Null), "b"), None);
        assert!(!Js::Num(0.0).truthy());
        assert!(Js::Arr(vec![]).truthy());
        assert_eq!(v.get("arr").unwrap().to_js_string(), "1,x,");
        assert_eq!(v.get("cmd").unwrap().to_js_string(), "5");
        assert!(!v.get("cmd").unwrap().is_object());
        assert!(v.get("arr").unwrap().is_object());
        let mut o = Js::obj(vec![("a", Js::num(1)), ("b", Js::num(2))]);
        o.set("a", Js::num(9));
        o.set("c", Js::num(3));
        assert_eq!(o.stringify(), r#"{"a":9,"b":2,"c":3}"#);
    }
}
