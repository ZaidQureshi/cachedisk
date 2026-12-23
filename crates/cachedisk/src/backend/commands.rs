//! `cachedisk backends` and `cachedisk volumes KIND`: the backends this build
//! has, and the volumes one of them could set a drive up on. The app builds
//! its setup pages from them. Both need no admin rights and change nothing.

#[cfg(test)]
use super::VolumeId;
use super::{kind, kind_names, kinds, AnswerKind, Answers, BackendKind, BackendSetup, Candidate, Found};
use crate::admin::fmt_size;
use crate::json::{obj, Json};
use std::io::BufRead;

/// `cachedisk backends [--json]`: each backend, its settings, and what
/// setup asks for it.
pub(crate) fn backends(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            _ => return Err(format!("unknown option {a:?}")),
        }
    }
    if as_json {
        print!("{}", backends_json().pretty());
    } else {
        print!("{}", backends_text());
    }
    Ok(())
}

fn backends_json() -> Json {
    let list: Vec<Json> = kinds()
        .iter()
        .map(|k| {
            let settings: Vec<Json> = k
                .settings()
                .iter()
                .map(|s| obj().add("key", s.key).add("about", s.about).add("needed", s.needed).add("path", s.path))
                .collect();
            let setup = k.setup().map(|setup| {
                let questions: Vec<Json> = setup
                    .questions()
                    .iter()
                    .map(|q| {
                        obj()
                            .add("key", q.key)
                            .add("option", option(q.key))
                            .add("title", q.title)
                            .add("about", q.about)
                            .add("answer", q.answer.name())
                            .add("needed", q.needed)
                            .add("with", q.with)
                    })
                    .collect();
                obj().add("questions", questions)
            });
            obj()
                .add("name", k.name())
                .add("title", k.title())
                .add("about", k.about())
                .add("settings", settings)
                .add("setup", setup)
        })
        .collect();
    obj().add("backends", list)
}

fn backends_text() -> String {
    let mut out = String::new();
    for k in kinds() {
        out += &format!("{}: {}\n  {}\n", k.name(), k.title(), k.about());
        let settings: Vec<String> = k
            .settings()
            .iter()
            .map(|s| if s.needed { format!("{} (needed)", s.key) } else { s.key.to_string() })
            .collect();
        out += &format!("  settings: {}\n", settings.join(", "));
        match k.setup() {
            Some(setup) => out += &format!("  volumes: {}\n", volumes_usage(k.name(), setup)),
            None => out += "  volumes: none to list (its settings are written by hand)\n",
        }
    }
    out
}

/// `cachedisk volumes iscsi --nas-portal TEXT [--nas-chap-user TEXT]
/// (nas_chap_secret on standard input)`.
fn volumes_usage(name: &str, setup: &dyn BackendSetup) -> String {
    let mut line = format!("cachedisk volumes {name}");
    let mut stdin = Vec::new();
    for q in setup.questions() {
        if q.answer == AnswerKind::Secret {
            stdin.push(q.key);
            continue;
        }
        let o = format!("--{} {}", option(q.key), q.answer.name().to_ascii_uppercase());
        line += &if q.needed { format!(" {o}") } else { format!(" [{o}]") };
    }
    if !stdin.is_empty() {
        line += &format!(" ({} on standard input)", stdin.join(", "));
    }
    line
}

/// A question's command line option: `nas-portal` for `nas_portal`.
fn option(key: &str) -> String {
    key.replace('_', "-")
}

/// `cachedisk volumes KIND [--OPTION VALUE]... [--json]`: the volumes the
/// backend finds with these answers to its questions. A secret is read
/// from the first line of standard input.
pub(crate) fn volumes(args: &[String]) -> Result<(), String> {
    let (k, answers, as_json) = volumes_args(args, read_secret)?;
    let setup = k.setup().ok_or("no setup")?;
    let mut found = setup.find(&answers)?;
    found.mark_in_use(&crate::drives::volumes_in_use());
    if as_json {
        print!("{}", found_json(k, &found).pretty());
    } else {
        print!("{}", found_text(&found));
    }
    Ok(())
}

/// The backend, the answers and `--json`, from the command line, and the
/// secrets from `secret` (which reads them).
fn volumes_args(
    args: &[String],
    mut secret: impl FnMut(&str, &str) -> Result<String, String>,
) -> Result<(&'static dyn BackendKind, Answers, bool), String> {
    let mut it = args.iter();
    let (mut name, mut as_json, mut given) = (None, false, Vec::new());
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => as_json = true,
            o if o.starts_with("--") && o.len() > 2 => given.push((&o[2..], crate::value(&mut it, a)?)),
            o if o.starts_with('-') => return Err(format!("unknown option {a:?}")),
            o if name.is_none() => name = Some(o),
            _ => return Err(format!("unexpected argument {a:?}")),
        }
    }
    let name =
        name.ok_or_else(|| format!("name a backend: cachedisk volumes {}", kind_names().replace(" or ", "|")))?;
    let k = kind(name).ok_or_else(|| format!("there is no backend {name:?}; the backends are {}", kind_names()))?;
    let setup = k
        .setup()
        .ok_or_else(|| format!("the {} backend has no volumes to list: its settings are written by hand", k.name()))?;
    let mut answers = Answers::new();
    for (o, v) in given {
        let q = setup
            .questions()
            .iter()
            .find(|q| option(q.key) == o)
            .ok_or_else(|| format!("unknown option \"--{o}\" (cachedisk {})", volumes_usage(k.name(), setup)))?;
        if q.answer == AnswerKind::Secret {
            return Err(format!("{} comes on standard input, never on the command line", q.key));
        }
        if answers.insert(q.key, v.to_string()).is_some() {
            return Err(format!("--{o} is given twice"));
        }
    }
    let needed = |q: &&super::Question| q.needed && q.answer != AnswerKind::Secret && !answers.contains_key(q.key);
    if let Some(q) = setup.questions().iter().find(needed) {
        return Err(format!("cachedisk volumes {} needs --{} ({})", k.name(), option(q.key), q.title));
    }
    for q in setup.questions().iter().filter(|q| q.answer == AnswerKind::Secret) {
        // A secret that goes with an answer (a CHAP secret with its user
        // name), or one that is always needed.
        let wanted = q.with.map_or(q.needed, |w| answers.contains_key(w));
        if wanted {
            let why = q.with.map_or_else(String::new, |w| format!("with --{}, ", option(w)));
            answers.insert(q.key, secret(q.key, &why)?);
        }
    }
    Ok((k, answers, as_json))
}

/// A secret: the first line of standard input.
fn read_secret(key: &str, why: &str) -> Result<String, String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| format!("cannot read {key}: {e}"))?;
    let secret = line.trim_end_matches(['\r', '\n']);
    if secret.is_empty() {
        return Err(format!("{why}{key} comes on standard input (one line)"));
    }
    Ok(secret.to_string())
}

fn found_json(k: &dyn BackendKind, f: &Found) -> Json {
    let about = f.about.iter().fold(obj(), |o, (key, v)| o.add(key, v.as_str()));
    let volumes: Vec<Json> = f.candidates.iter().map(candidate_json).collect();
    obj().add("backend", k.name()).add("about", about).add("volumes", volumes)
}

fn candidate_json(c: &Candidate) -> Json {
    let pick = c.pick.iter().fold(obj(), |o, (key, v)| o.add(key, v.as_str()));
    let (contents, contents_error) = match &c.contents {
        Ok(x) => (x.json(), None),
        Err(e) => (Json::Null, Some(e.as_str())),
    };
    obj()
        .add("pick", pick)
        .add("title", c.title.as_str())
        .add("detail", c.detail.as_str())
        .add("named", c.named.as_str())
        .add("size_bytes", c.size)
        .add("sector", c.sector)
        .add("contents", contents)
        .add("contents_error", contents_error)
        .add("erases", c.erases.clone())
        .add("warnings", c.warnings.clone())
        .add("blocked", c.blocked.clone())
        .add("in_use_by", c.in_use_by.clone())
        .add("name", c.name.clone())
}

fn found_text(f: &Found) -> String {
    let about: Vec<String> = f.about.iter().map(|(k, v)| format!("{k} {v}")).collect();
    let mut out = format!("{} volume(s) found", f.candidates.len());
    if !about.is_empty() {
        out += &format!(" ({})", about.join(", "));
    }
    out += ".\n";
    for c in &f.candidates {
        let mut line = format!("  {}:", c.title);
        if let Some(size) = c.size {
            line += &format!(" {},", fmt_size(size));
        }
        line += &match &c.contents {
            Ok(x) => format!(" {}", x.describe()),
            Err(e) => format!(" cannot tell what it holds ({e})"),
        };
        out += &line;
        out += "\n";
        if !c.detail.is_empty() {
            out += &format!("    {}\n", c.detail);
        }
        let pick: Vec<String> = c.pick.iter().map(|(k, v)| format!("{k} = {v}")).collect();
        out += &format!("    picked by: {}\n", pick.join(", "));
        if let Some(e) = &c.erases {
            out += &format!("    setting a drive up on it erases {e}\n");
        }
        for w in &c.warnings {
            out += &format!("    warning: {w}\n");
        }
        if let Some(b) = &c.blocked {
            out += &format!("    cannot hold a drive: {b}\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::Contents;
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn every_backend_is_listed() {
        let j = backends_json().pretty();
        for k in kinds() {
            assert!(j.contains(&format!("\"name\": \"{}\"", k.name())), "{j}");
            for s in k.settings() {
                assert!(j.contains(&format!("\"key\": \"{}\"", s.key)), "{}", s.key);
            }
        }
        assert!(j.contains("\"option\": \"nas-chap-user\""), "{j}");
        assert!(j.contains("\"with\": \"nas_chap_user\""), "{j}");
        let t = backends_text();
        assert!(t.contains("settings: nas_serial (needed), nas_target"), "{t}");
        assert!(
            t.contains(
                "volumes: cachedisk volumes iscsi --nas-portal TEXT [--nas-chap-user TEXT] (nas_chap_secret on \
                 standard input)"
            ),
            "{t}"
        );
        assert!(t.contains("file: ") && t.contains("settings: nas_path (needed), nas_sector"), "{t}");
    }

    #[test]
    fn volumes_takes_answers_and_reads_secrets() {
        let no_secret = |k: &str, _: &str| -> Result<String, String> { panic!("{k} was read") };
        let (k, a, json) = volumes_args(&args("iSCSI --nas-portal nas.lan:3261 --json"), no_secret).unwrap();
        assert_eq!((k.name(), json), ("iscsi", true));
        assert_eq!(a.into_iter().collect::<Vec<_>>(), [("nas_portal", "nas.lan:3261".to_string())]);
        let mut asked = Vec::new();
        let (_, a, json) = volumes_args(&args("iscsi --nas-chap-user pc --nas-portal n"), |k, why| {
            asked.push(format!("{why}{k}"));
            Ok("a secret of 14".into())
        })
        .unwrap();
        assert!(!json);
        assert_eq!(asked, ["with --nas-chap-user, nas_chap_secret"]);
        assert_eq!(a.get("nas_chap_secret").map(String::as_str), Some("a secret of 14"));
        let e = |line: &str| volumes_args(&args(line), no_secret).unwrap_err();
        assert!(e("iscsi").contains("needs --nas-portal"), "{}", e("iscsi"));
        assert!(e("iscsi --nas-portal n --nas-chap-secret s").contains("standard input"));
        assert!(e("iscsi --nas-portal n --colour blue").contains("unknown option \"--colour\""));
        assert!(e("iscsi --nas-portal n --nas-portal m").contains("twice"));
        assert!(e("iscsi --nas-portal").contains("needs a value"));
        assert!(e("file").contains("written by hand"));
        assert!(e("floppy").contains("the backends are iscsi, disk, nbd or file"));
        assert!(e("").contains("name a backend"));
        assert!(e("iscsi file").contains("unexpected argument"));
    }

    #[test]
    fn found_volumes_in_json_and_words() {
        let mut found = Found {
            about: vec![("portal", "192.0.2.10:3260".into())],
            candidates: vec![
                Candidate {
                    pick: vec![("nas_target", "iqn.x:media".into()), ("nas_serial", "6589cfc".into())],
                    title: "iqn.x:media".into(),
                    detail: "TrueNAS iSCSI Disk, serial 6589cfc, at 192.0.2.10:3260".into(),
                    named: "iqn.x:media".into(),
                    size: Some(300 << 30),
                    sector: Some(4096),
                    contents: Ok(Contents::Other("an NTFS file system".into())),
                    erases: Some("what it holds (an NTFS file system)".into()),
                    warnings: vec!["not thin".into()],
                    blocked: None,
                    volume: Some(VolumeId { backend: "iscsi", value: "6589CFC".into() }),
                    in_use_by: None,
                    name: Some("media".into()),
                },
                Candidate {
                    pick: vec![("nas_target", "iqn.x:locked".into())],
                    title: "iqn.x:locked".into(),
                    detail: String::new(),
                    named: "iqn.x:locked".into(),
                    size: None,
                    sector: None,
                    contents: Err("login refused".into()),
                    erases: None,
                    warnings: Vec::new(),
                    blocked: Some("login refused".into()),
                    volume: None,
                    in_use_by: None,
                    name: None,
                },
            ],
        };
        found.mark_in_use(&[("media".into(), VolumeId { backend: "iscsi", value: "6589cfc".into() })]);
        let k = kind("iscsi").unwrap();
        let j = found_json(k, &found).pretty();
        for want in [
            "\"in_use_by\": \"media\"",
            "\"blocked\": \"the drive media uses it\"",
            "\"backend\": \"iscsi\"",
            "\"portal\": \"192.0.2.10:3260\"",
            "\"nas_serial\": \"6589cfc\"",
            "\"size_bytes\": 322122547200",
            "\"kind\": \"other\"",
            "\"contents_error\": \"login refused\"",
            "\"blocked\": \"login refused\"",
            "\"name\": \"media\"",
            "\"name\": null",
            "\"named\": \"iqn.x:locked\"",
        ] {
            assert!(j.contains(want), "{want} in {j}");
        }
        let t = found_text(&found);
        assert!(t.starts_with("2 volume(s) found (portal 192.0.2.10:3260).\n"), "{t}");
        assert!(t.contains("  iqn.x:media: 300.0 GiB, holds other data (an NTFS file system)\n"), "{t}");
        assert!(t.contains("    picked by: nas_target = iqn.x:media, nas_serial = 6589cfc\n"), "{t}");
        assert!(t.contains("    setting a drive up on it erases what it holds (an NTFS file system)\n"), "{t}");
        assert!(t.contains("  iqn.x:locked: cannot tell what it holds (login refused)\n"), "{t}");
        assert!(t.contains("    cannot hold a drive: login refused\n"), "{t}");
    }
}
