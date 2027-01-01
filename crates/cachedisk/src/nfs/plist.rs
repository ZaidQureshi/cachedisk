//! As much of Apple's XML property lists as `hdiutil info -plist` and `diskutil list -plist` print.

use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Dict(BTreeMap<String, Value>),
    Array(Vec<Value>),
    String(String),
    Integer(i64),
    Bool(bool),
    /// Real numbers, dates and data, as written.
    Other(String),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(d) => d.get(key),
            _ => None,
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    /// Empty for other values.
    pub fn array(&self) -> &[Value] {
        match self {
            Value::Array(a) => a,
            _ => &[],
        }
    }

    #[cfg(test)]
    pub fn int(&self) -> Option<i64> {
        match self {
            Value::Integer(i) => Some(*i),
            _ => None,
        }
    }

    /// Adds every value under `key` to `out`, at any depth.
    pub fn find_all<'a>(&'a self, key: &str, out: &mut Vec<&'a Value>) {
        if let Value::Dict(d) = self {
            for (k, v) in d {
                if k == key {
                    out.push(v);
                }
                v.find_all(key, out);
            }
        }
        for v in self.array() {
            v.find_all(key, out);
        }
    }
}

/// `None` if the text is not a property list, or one that this does not read.
pub(crate) fn parse(text: &str) -> Option<Value> {
    let mut p = Parser(text);
    p.until("<plist")?;
    p.until(">")?;
    p.value()
}

/// Holds the text that is still to be read.
struct Parser<'a>(&'a str);

impl<'a> Parser<'a> {
    /// The text before the next `end`; goes on after that.
    fn until(&mut self, end: &str) -> Option<&'a str> {
        let (text, rest) = self.0.split_once(end)?;
        self.0 = rest;
        Some(text)
    }

    fn skip_space_and_comments(&mut self) {
        self.0 = self.0.trim_start();
        while self.0.starts_with("<!--") {
            if self.until("-->").is_none() {
                self.0 = "";
            }
            self.0 = self.0.trim_start();
        }
    }

    /// The name of the next tag, and whether it closes itself.
    fn open(&mut self) -> Option<(&'a str, bool)> {
        self.skip_space_and_comments();
        if !self.0.starts_with('<') || self.0.starts_with("</") {
            return None;
        }
        let tag = &self.until(">")?[1..];
        Some((tag.trim_end_matches('/').split_whitespace().next()?, tag.ends_with('/')))
    }

    /// Goes past `</name>` if that is next.
    fn close(&mut self, name: &str) -> bool {
        self.skip_space_and_comments();
        let rest = self.0.strip_prefix("</").and_then(|r| r.strip_prefix(name)?.strip_prefix('>'));
        self.0 = rest.unwrap_or(self.0);
        rest.is_some()
    }

    /// What an open element without children holds.
    fn text(&mut self, name: &str) -> Option<String> {
        self.until(&format!("</{name}>")).map(unescape)
    }

    fn value(&mut self) -> Option<Value> {
        let (name, empty) = self.open()?;
        Some(match name {
            "dict" => {
                let mut d = BTreeMap::new();
                while !empty && !self.close(name) {
                    if self.open()?.0 != "key" {
                        return None;
                    }
                    d.insert(self.text("key")?, self.value()?);
                }
                Value::Dict(d)
            }
            "array" => {
                let mut a = Vec::new();
                while !empty && !self.close(name) {
                    a.push(self.value()?);
                }
                Value::Array(a)
            }
            "true" | "false" => Value::Bool(name == "true"),
            _ => {
                let text = if empty { String::new() } else { self.text(name)? };
                match name {
                    "string" => Value::String(text),
                    "integer" if !empty => Value::Integer(text.trim().parse().ok()?),
                    _ => Value::Other(text),
                }
            }
        })
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some((before, after)) = rest.split_once('&') {
        out += before;
        let known = after.split_once(';').and_then(|(name, after)| Some((entity(name)?, after)));
        let (c, next) = known.unwrap_or(('&', after));
        out.push(c);
        rest = next;
    }
    out + rest
}

fn entity(name: &str) -> Option<char> {
    let code = match name {
        "amp" => return Some('&'),
        "lt" => return Some('<'),
        "gt" => return Some('>'),
        "quot" => return Some('"'),
        "apos" => return Some('\''),
        _ => name.strip_prefix('#')?,
    };
    let code = match code.strip_prefix('x') {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => code.parse(),
    };
    char::from_u32(code.ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `hdiutil info -plist` prints, shortened.
    const HDIUTIL_INFO: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>framework</key>
	<string>671.100.2</string>
	<key>images</key>
	<array>
		<dict>
			<key>image-path</key>
			<string>/private/var/run/cachedisk/games/disk.img</string>
			<key>image-type</key>
			<string>read/write raw &amp; plain</string>
			<key>removable</key>
			<false/>
			<key>system-entities</key>
			<array>
				<dict>
					<key>content-hint</key>
					<string>GUID_partition_scheme</string>
					<key>dev-entry</key>
					<string>/dev/disk5</string>
				</dict>
				<dict>
					<key>content-hint</key>
					<string>Apple_APFS</string>
					<key>dev-entry</key>
					<string>/dev/disk5s1</string>
				</dict>
			</array>
			<key>writeable</key>
			<true/>
			<key>size</key>
			<integer>68719476736</integer>
		</dict>
	</array>
</dict>
</plist>
"#;

    #[test]
    fn reads_hdiutil_info() {
        let v = parse(HDIUTIL_INFO).unwrap();
        let images = v.get("images").unwrap().array();
        assert_eq!(images.len(), 1);
        let i = &images[0];
        assert_eq!(i.get("image-path").and_then(Value::str), Some("/private/var/run/cachedisk/games/disk.img"));
        assert_eq!(i.get("image-type").and_then(Value::str), Some("read/write raw & plain"));
        assert_eq!(i.get("writeable"), Some(&Value::Bool(true)));
        assert_eq!(i.get("size").and_then(Value::int), Some(68_719_476_736));
        let mut devs = Vec::new();
        i.find_all("dev-entry", &mut devs);
        let devs: Vec<&str> = devs.iter().filter_map(|v| v.str()).collect();
        assert_eq!(devs, ["/dev/disk5", "/dev/disk5s1"]);
    }

    #[test]
    fn empty_and_odd_values() {
        let v = parse(
            "<plist><dict><key>a</key><array/><key>b</key><dict/><key>c</key><real>1.5</real>\
                       <key>d</key><string>x&#38;y&#x41;&bogus;</string><key>e</key><string/></dict></plist>",
        )
        .unwrap();
        assert_eq!(v.get("a"), Some(&Value::Array(vec![])));
        assert_eq!(v.get("b"), Some(&Value::Dict(BTreeMap::new())));
        assert_eq!(v.get("c"), Some(&Value::Other("1.5".into())));
        assert_eq!(v.get("d").and_then(Value::str), Some("x&yA&bogus;"));
        assert_eq!(v.get("e").and_then(Value::str), Some(""));
        assert!(parse("not a plist").is_none());
        assert!(parse("<plist><dict><key>a</key>").is_none());
    }
}
