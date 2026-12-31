//! `cachedisk backends` and `cachedisk volumes KIND`, which the app builds its setup pages from. Neither
//! needs admin rights or changes anything.

#[cfg(test)]
use super::VolumeId;
use super::{kind, kind_names, kinds, AnswerKind, Answers, BackendKind, BackendSetup, Candidate, Found};
use crate::admin::fmt_size;
use crate::json::{obj, Json};
use std::io::BufRead;

pub(crate) fn backends(args: &[String]) -> Result<(), String> {
    if let Some(a) = args.iter().find(|a| *a != "--json") {
        return Err(format!("unknown option {a:?}"));
    }
    print!("{}", if args.is_empty() { backends_text() } else { backends_json().pretty() });
    Ok(())
}

fn backends_json() -> Json {
    let setting = |s: &super::Setting| {
        obj().add("key", s.key).add("about", s.about).add("needed", s.needed).add("path", s.path)
    };
    let question = |q: &super::Question| {
        obj()
            .add("key", q.key)
            .add("option", option(q.key))
            .add("title", q.title)
            .add("about", q.about)
            .add("answer", q.answer.name())
            .add("needed", q.needed)
            .add("with", q.with)
    };
    let backend = |k: &&dyn BackendKind| {
        let settings: Vec<Json> = k.settings().iter().map(setting).collect();
        let questions = |s: &dyn BackendSetup| s.questions().iter().map(question).collect::<Vec<_>>();
        obj()
            .add("name", k.name())
            .add("title", k.title())
            .add("about", k.about())
            .add("settings", settings)
            .add("setup", k.setup().map(|s| obj().add("questions", questions(s))))
    };
    obj().add("backends", kinds().iter().map(backend).collect::<Vec<_>>())
}

fn backends_text() -> String {
    let mut out = String::new();
    for k in kinds() {
        let settings: Vec<String> =
            k.settings().iter().map(|s| format!("{}{}", s.key, if s.needed { " (needed)" } else { "" })).collect();
        let volumes = match k.setup() {
            Some(setup) => volumes_usage(k.name(), setup),
            None => "none to list (its settings are written by hand)".into(),
        };
        out += &format!("{}: {}\n  {}\n", k.name(), k.title(), k.about());
        out += &format!("  settings: {}\n  volumes: {volumes}\n", settings.join(", "));
    }
    out
}

/// The command line of `volumes` for a backend: `[...]` around what may be left out.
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

/// A question's command line option, without the dashes before it.
fn option(key: &str) -> String {
    key.replace('_', "-")
}

pub(crate) fn volumes(args: &[String]) -> Result<(), String> {
    let (k, answers, as_json) = volumes_args(args, read_secret)?;
    let mut found = k.setup().ok_or("no setup")?.find(&answers)?;
    found.mark_in_use(&crate::drives::volumes_in_use());
    print!("{}", if as_json { found_json(k, &found).pretty() } else { found_text(&found) });
    Ok(())
}

/// The backend, the answers and whether `--json` was given. `secret` reads the secret with a key; its
/// second argument starts the message for a missing one.
fn volumes_args(
    args: &[String],
    mut secret: impl FnMut(&str, &str) -> Result<String, String>,
) -> Result<(&'static dyn BackendKind, Answers, bool), String> {
    let mut it = args.iter();
    let (mut name, mut as_json, mut given) = (None, false, Vec::new());
    while let Some(a) = it.next() {
        match a.strip_prefix("--") {
            Some("json") => as_json = true,
            Some(o) if !o.is_empty() => given.push((o, crate::value(&mut it, a)?)),
            _ if a.starts_with('-') => return Err(format!("unknown option {a:?}")),
            _ if name.is_none() => name = Some(a),
            _ => return Err(format!("unexpected argument {a:?}")),
        }
    }
    let name =
        name.ok_or_else(|| format!("name a backend: cachedisk volumes {}", kind_names().replace(" or ", "|")))?;
    let k = kind(name).ok_or_else(|| format!("there is no backend {name:?}; the backends are {}", kind_names()))?;
    let name = k.name();
    let setup = k
        .setup()
        .ok_or_else(|| format!("the {name} backend has no volumes to list: its settings are written by hand"))?;
    let questions = setup.questions();
    let mut answers = Answers::new();
    for (o, v) in given {
        let q = questions
            .iter()
            .find(|q| option(q.key) == o)
            .ok_or_else(|| format!("unknown option \"--{o}\" (cachedisk {})", volumes_usage(name, setup)))?;
        if q.answer == AnswerKind::Secret {
            return Err(format!("{} comes on standard input, never on the command line", q.key));
        }
        if answers.insert(q.key, v.into()).is_some() {
            return Err(format!("--{o} is given twice"));
        }
    }
    let (secrets, texts): (Vec<_>, Vec<_>) = questions.iter().partition(|q| q.answer == AnswerKind::Secret);
    if let Some(q) = texts.iter().find(|q| q.needed && !answers.contains_key(q.key)) {
        return Err(format!("cachedisk volumes {name} needs --{} ({})", option(q.key), q.title));
    }
    for q in secrets {
        let (wanted, why) = match q.with {
            Some(w) => (answers.contains_key(w), format!("with --{}, ", option(w))),
            None => (q.needed, String::new()),
        };
        if wanted {
            answers.insert(q.key, secret(q.key, &why)?);
        }
    }
    Ok((k, answers, as_json))
}

/// The next line of standard input.
fn read_secret(key: &str, why: &str) -> Result<String, String> {
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| format!("cannot read {key}: {e}"))?;
    let secret = line.trim_end_matches(['\r', '\n']);
    if secret.is_empty() {
        return Err(format!("{why}{key} comes on standard input (one line)"));
    }
    Ok(secret.into())
}

fn pairs_json(pairs: &[(&str, String)]) -> Json {
    pairs.iter().fold(obj(), |o, (key, v)| o.add(key, v.as_str()))
}

fn found_json(k: &dyn BackendKind, f: &Found) -> Json {
    let volumes: Vec<Json> = f.candidates.iter().map(candidate_json).collect();
    obj().add("backend", k.name()).add("about", pairs_json(&f.about)).add("volumes", volumes)
}

fn candidate_json(c: &Candidate) -> Json {
    obj()
        .add("pick", pairs_json(&c.pick))
        .add("title", c.title.as_str())
        .add("detail", c.detail.as_str())
        .add("named", c.named.as_str())
        .add("size_bytes", c.size)
        .add("sector", c.sector)
        .add("contents", c.contents.as_ref().ok().map(|x| x.json()))
        .add("contents_error", c.contents.as_ref().err().map(String::as_str))
        .add("erases", c.erases.clone())
        .add("warnings", c.warnings.clone())
        .add("blocked", c.blocked.clone())
        .add("in_use_by", c.in_use_by.clone())
        .add("name", c.name.clone())
}

fn found_text(f: &Found) -> String {
    let join = |pairs: &[(&str, String)], between: &str| {
        pairs.iter().map(|(k, v)| format!("{k}{between}{v}")).collect::<Vec<_>>().join(", ")
    };
    let mut out = format!("{} volume(s) found", f.candidates.len());
    if !f.about.is_empty() {
        out += &format!(" ({})", join(&f.about, " "));
    }
    out += ".\n";
    for c in &f.candidates {
        out += &format!("  {}:", c.title);
        if let Some(size) = c.size {
            out += &format!(" {},", fmt_size(size));
        }
        out += &match &c.contents {
            Ok(x) => format!(" {}\n", x.describe()),
            Err(e) => format!(" cannot tell what it holds ({e})\n"),
        };
        let mut line = |text: String| out += &format!("    {text}\n");
        if !c.detail.is_empty() {
            line(c.detail.clone());
        }
        line(format!("picked by: {}", join(&c.pick, " = ")));
        if let Some(e) = &c.erases {
            line(format!("setting a drive up on it erases {e}"));
        }
        for w in &c.warnings {
            line(format!("warning: {w}"));
        }
        if let Some(b) = &c.blocked {
            line(format!("cannot hold a drive: {b}"));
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
