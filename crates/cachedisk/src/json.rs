use std::collections::BTreeMap;
use std::path::Path;

/// Objects keep their keys in the order they were added.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

macro_rules! json_from {
    ($($v:ident: $t:ty => $json:expr;)*) => {
        $(impl From<$t> for Json {
            fn from($v: $t) -> Json {
                $json
            }
        })*
    };
}

json_from! {
    v: bool => Json::Bool(v);
    v: u32 => Json::Int(v.into());
    v: u64 => Json::Int(i64::try_from(v).unwrap_or(i64::MAX));
    v: f64 => Json::Num(v);
    v: &str => Json::Str(v.into());
    v: String => Json::Str(v);
    v: &Path => Json::Str(v.to_string_lossy().into());
}

impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(v: Option<T>) -> Json {
        v.map_or(Json::Null, Into::into)
    }
}

impl<T: Into<Json>> From<Vec<T>> for Json {
    fn from(v: Vec<T>) -> Json {
        Json::Arr(v.into_iter().map(Into::into).collect())
    }
}

pub fn obj() -> Json {
    Json::Obj(Vec::new())
}

impl Json {
    /// Adds a key to an object; does nothing to other values.
    pub fn add(mut self, key: &str, value: impl Into<Json>) -> Json {
        if let Json::Obj(v) = &mut self {
            v.push((key.into(), value.into()));
        }
        self
    }

    /// Indented by two spaces, ending in a newline.
    pub fn pretty(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, "\n");
        s + "\n"
    }

    /// `line` is a line break and the indentation of the line the value starts on.
    fn write(&self, out: &mut String, line: &str) {
        match self {
            Json::Num(n) if n.is_finite() => {
                let t = n.to_string();
                *out += &t;
                if !t.contains('.') {
                    *out += ".0";
                }
            }
            Json::Null | Json::Num(_) => *out += "null",
            Json::Bool(b) => *out += &b.to_string(),
            Json::Int(n) => *out += &n.to_string(),
            Json::Str(s) => quote(out, s),
            Json::Arr(v) => items(out, line, ['[', ']'], v, |out, x, line| x.write(out, line)),
            Json::Obj(v) => items(out, line, ['{', '}'], v, |out, (k, x), line| {
                quote(out, k);
                *out += ": ";
                x.write(out, line);
            }),
        }
    }
}

fn items<T>(out: &mut String, line: &str, [open, close]: [char; 2], v: &[T], write: impl Fn(&mut String, &T, &str)) {
    out.push(open);
    let inner = format!("{line}  ");
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        *out += &inner;
        write(out, x, &inner);
    }
    if !v.is_empty() {
        *out += line;
    }
    out.push(close);
}

fn quote(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => *out += "\\\"",
            '\\' => *out += "\\\\",
            '\n' => *out += "\\n",
            '\r' => *out += "\\r",
            '\t' => *out += "\\t",
            c if c.is_ascii_control() => *out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A status file's keys as an object: what counts or measures as numbers, the rest as text.
pub fn status_object(st: &BTreeMap<String, String>) -> Json {
    st.iter().fold(obj(), |o, (k, v)| {
        let numeric = matches!(k.as_str(), "pid" | "nas_outages" | "prefetch_job" | "prefetch_queued")
            || crate::status::is_raw_key(k);
        match v.parse::<u64>() {
            Ok(n) if numeric => o.add(k, n),
            _ => o.add(k, v.as_str()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_every_kind() {
        let j = obj()
            .add("name", "games")
            .add("size_bytes", 8u64 << 40)
            .add("ratio", 0.5)
            .add("whole", 2.0)
            .add("nothing", Json::Null)
            .add("missing", None::<u64>)
            .add("ok", true)
            .add("list", vec!["a", "b"])
            .add("empty", Vec::<u64>::new())
            .add("inner", obj().add("x", true));
        assert_eq!(
            j.pretty(),
            r#"{
  "name": "games",
  "size_bytes": 8796093022208,
  "ratio": 0.5,
  "whole": 2.0,
  "nothing": null,
  "missing": null,
  "ok": true,
  "list": [
    "a",
    "b"
  ],
  "empty": [],
  "inner": {
    "x": true
  }
}
"#
        );
    }

    #[test]
    fn escapes_strings() {
        let j = Json::from("C:\\ProgramData\\cachedisk\\a \"b\"\n\t\u{1}\u{7f}é");
        assert_eq!(j.pretty(), "\"C:\\\\ProgramData\\\\cachedisk\\\\a \\\"b\\\"\\n\\t\\u0001\\u007fé\"\n");
        assert_eq!(Json::Num(f64::NAN).pretty(), "null\n");
        assert_eq!(Json::from(u64::MAX).pretty(), format!("{}\n", i64::MAX));
    }

    #[test]
    fn status_numbers_stay_numbers() {
        let st = crate::status::parse_status(
            "# x\nname = games\npid = 42\nlog_used_bytes = 1024\nupdated_unix = 5\nlog = 1.0 MiB of 4.0 MiB used\n\
             detached_unix_ms = 7\nnas_outages = 3\nversion = 0.1.0\nprefetch = done: 2077, 1.0 GiB fetched\n\
             prefetch_job = 9\nprefetch_state = done\nprefetch_label = 2077\nprefetch_queued = 0\n\
             prefetch_fetched_bytes = 1073741824\n",
        );
        let j = status_object(&st).pretty();
        for want in [
            "\"pid\": 42",
            "\"log_used_bytes\": 1024",
            "\"updated_unix\": 5",
            "\"detached_unix_ms\": 7",
            "\"nas_outages\": 3",
            "\"version\": \"0.1.0\"",
            "\"log\": \"1.0 MiB of 4.0 MiB used\"",
            "\"prefetch\": \"done: 2077, 1.0 GiB fetched\"",
            "\"prefetch_job\": 9",
            "\"prefetch_state\": \"done\"",
            "\"prefetch_label\": \"2077\"",
            "\"prefetch_queued\": 0",
            "\"prefetch_fetched_bytes\": 1073741824",
        ] {
            assert!(j.contains(want), "{want} in {j}");
        }
    }
}
