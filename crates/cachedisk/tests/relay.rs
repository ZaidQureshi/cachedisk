//! A change keeps going when nobody reads what it prints: the app that
//! asked for it may go away mid-way (its window closed), and what the
//! change prints then has nowhere to go. Before the relay, the next line
//! it printed made it panic, half done.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};

/// `cachedisk setup` with a request it refuses, which it reads before it
/// prints anything: its `error:` line and the error itself come after.
fn setup() -> Child {
    Command::new(env!("CARGO_BIN_EXE_cachedisk"))
        .arg("setup")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cannot run cachedisk")
}

fn send_request(child: &mut Child) {
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"cache_size = 4G\nend\n").unwrap();
}

const ERROR: &str = "the request has no name";

#[test]
fn what_a_change_prints_comes_through() {
    let mut child = setup();
    send_request(&mut child);
    let out = child.wait_with_output().unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout, format!("error: {ERROR}\n"));
    assert_eq!(stderr.trim_end(), format!("cachedisk: {ERROR}"));
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn a_change_ends_as_it_would_when_nobody_reads_its_output() {
    let mut child = setup();
    drop(child.stdout.take());
    send_request(&mut child);
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.trim_end(), format!("cachedisk: {ERROR}"));
    assert_eq!(out.status.code(), Some(1), "{stderr}");
}

#[test]
fn a_change_ends_as_it_would_when_nobody_reads_its_errors() {
    let mut child = setup();
    drop(child.stderr.take());
    send_request(&mut child);
    let mut stdout = String::new();
    child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
    let status = child.wait().unwrap();
    assert_eq!(stdout, format!("error: {ERROR}\n"));
    assert_eq!(status.code(), Some(1));
}
