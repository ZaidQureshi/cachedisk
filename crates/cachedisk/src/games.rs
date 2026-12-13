//! `cachedisk games`: the Steam games on the drives being served, with each
//! game's size and how much of it is on the SSD cache; and the lookup that
//! `cachedisk prefetch --game` uses.
//!
//! Steam libraries are found on the drives themselves, without Steam, its
//! sign-in, the registry or the network: a library is a folder holding a
//! `steamapps` folder with `appmanifest_<id>.acf` files, looked for up to
//! three folders deep on each mounted file system of a drive (`G:\SteamLibrary`
//! is two). Each manifest names the game, its folder under
//! `steamapps/common` and its size. A game's files are that folder, plus its
//! workshop items, its shader cache and (Linux) its Proton prefix where the
//! library holds them.
//!
//! Sizes come from the manifests, at once. How much of a game is on the SSD
//! takes a walk of its files and a count by the drive's serve or service
//! (as `cachedisk prefetch --plan` does), so it follows game by game.

use crate::config::Config;
use crate::control::{self, decode, field, num};
use crate::fsmap::{volume_of, Disk};
use crate::prefetch::{self, json_str};
use crate::value;
use std::path::{Path, PathBuf};

const HELP: &str = "\
Usage: cachedisk games [options]

Lists the Steam games on the drives being served: each game's size and how
much of it is on the drive's SSD cache. cachedisk prefetch --game NAME loads
one into the cache. Steam libraries are found on the drives themselves (a
folder holding steamapps, up to three folders deep); Steam need not run.

Options:
  -c, --config FILE   Only the drive of this configuration (also a drive
                      served from a console)
  --drive NAME        Only the installed drive of this name
  --library DIR       Also look in this Steam library (the folder holding
                      steamapps), on any drive being served
  --quick             Sizes only: no walk of the games' files to find how
                      much of each is on the SSD
  --json              One JSON line per game, then one per game with how
                      much of it is on the SSD, then a last line
";

/// How deep under a mounted file system's root a `steamapps` folder is
/// looked for (`G:\SteamLibrary\steamapps` is 2).
const LIBRARY_DEPTH: usize = 3;
/// At most this many folders are listed looking for libraries on one file
/// system.
const MAX_FOLDERS_LISTED: usize = 20_000;
/// Manifests bigger than this are not Steam's.
const MAX_MANIFEST: u64 = 1 << 20;

// ------------------------------------------------------------ manifests --

/// A value in Valve's KeyValues text format (`.acf`, `.vdf`): a string or a
/// block of named values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kv {
    Str(String),
    Block(Vec<(String, Kv)>),
}

impl Kv {
    /// The value named `key` in a block (names compare without case).
    pub(crate) fn get(&self, key: &str) -> Option<&Kv> {
        match self {
            Kv::Block(items) => items.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v),
            Kv::Str(_) => None,
        }
    }

    pub(crate) fn str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Kv::Str(s) => Some(s),
            Kv::Block(_) => None,
        }
    }

    pub(crate) fn num(&self, key: &str) -> Option<u64> {
        self.str(key)?.trim().parse().ok()
    }
}

/// Reads KeyValues text: `"key" "value"` and `"key" { ... }`, with `//`
/// comments, unquoted words, and `\"`, `\\`, `\n` and `\t` in quoted
/// strings.
pub(crate) fn parse_kv(text: &str) -> Result<Kv, String> {
    let mut tokens = Tokens { chars: text.chars().peekable(), line: 1 };
    let items = block(&mut tokens, 0)?;
    Ok(Kv::Block(items))
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Text(String),
    Open,
    Close,
}

struct Tokens<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    line: usize,
}

impl Tokens<'_> {
    fn next(&mut self) -> Result<Option<Token>, String> {
        loop {
            match self.chars.peek().copied() {
                None => return Ok(None),
                Some('\n') => {
                    self.line += 1;
                    self.chars.next();
                }
                Some(c) if c.is_whitespace() || c == '\u{feff}' => {
                    self.chars.next();
                }
                Some('/') => {
                    self.chars.next();
                    if self.chars.peek() == Some(&'/') {
                        while self.chars.peek().is_some_and(|&c| c != '\n') {
                            self.chars.next();
                        }
                    } else {
                        return Ok(Some(Token::Text(self.word("/"))));
                    }
                }
                Some('{') => {
                    self.chars.next();
                    return Ok(Some(Token::Open));
                }
                Some('}') => {
                    self.chars.next();
                    return Ok(Some(Token::Close));
                }
                Some('"') => {
                    self.chars.next();
                    let mut s = String::new();
                    loop {
                        match self.chars.next() {
                            None => return Err(format!("line {}: a quoted string does not end", self.line)),
                            Some('"') => break,
                            Some('\\') => match self.chars.next() {
                                Some('n') => s.push('\n'),
                                Some('t') => s.push('\t'),
                                Some(c) => s.push(c),
                                None => return Err(format!("line {}: a quoted string does not end", self.line)),
                            },
                            Some(c) => {
                                if c == '\n' {
                                    self.line += 1;
                                }
                                s.push(c)
                            }
                        }
                    }
                    return Ok(Some(Token::Text(s)));
                }
                Some(_) => return Ok(Some(Token::Text(self.word("")))),
            }
        }
    }

    /// An unquoted word, which ends at white space, a brace or a quote.
    fn word(&mut self, start: &str) -> String {
        let mut s = start.to_string();
        while let Some(&c) = self.chars.peek() {
            if c.is_whitespace() || matches!(c, '{' | '}' | '"') {
                break;
            }
            s.push(c);
            self.chars.next();
        }
        s
    }
}

fn block(t: &mut Tokens, depth: usize) -> Result<Vec<(String, Kv)>, String> {
    if depth > 32 {
        return Err(format!("line {}: blocks nested too deep", t.line));
    }
    let mut items = Vec::new();
    loop {
        let key = match t.next()? {
            None if depth == 0 => return Ok(items),
            None => return Err(format!("line {}: a block does not end", t.line)),
            Some(Token::Close) if depth > 0 => return Ok(items),
            Some(Token::Close) => return Err(format!("line {}: a block ends that did not start", t.line)),
            Some(Token::Open) => return Err(format!("line {}: a block without a name", t.line)),
            Some(Token::Text(k)) => k,
        };
        match t.next()? {
            Some(Token::Text(v)) => items.push((key, Kv::Str(v))),
            Some(Token::Open) => items.push((key, Kv::Block(block(t, depth + 1)?))),
            _ => return Err(format!("line {}: {key:?} has no value", t.line)),
        }
    }
}

/// An installed Steam game, from its manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Game {
    pub appid: u64,
    pub name: String,
    /// Its folder's name under `steamapps/common`.
    pub installdir: String,
    /// What Steam says the game takes on the disk.
    pub size: u64,
    /// When it was last played (Unix seconds), where Steam says.
    pub last_played: Option<u64>,
    /// Steam's state: 4 is installed, 2 an update is due, 1024 one is
    /// under way.
    pub state_flags: u64,
    /// The library: the folder holding `steamapps`.
    pub library: PathBuf,
    /// Its folders that exist: the game's, then its workshop items, shader
    /// cache and Proton prefix.
    pub folders: Vec<PathBuf>,
}

impl Game {
    pub(crate) fn installed(&self) -> bool {
        self.state_flags & 4 != 0
    }
}

/// A game from the text of `appmanifest_<id>.acf` in the library
/// `library`; None if it is not a game's manifest.
pub(crate) fn game_from_manifest(text: &str, library: &Path) -> Result<Game, String> {
    let kv = parse_kv(text)?;
    let app = kv.get("AppState").ok_or("it has no AppState")?;
    let appid = app.num("appid").ok_or("it has no appid")?;
    let installdir = app.str("installdir").filter(|d| !d.is_empty()).ok_or("it names no installdir")?;
    // A name that would leave the library's common folder is not Steam's.
    if installdir.contains(['/', '\\']) || installdir == ".." || installdir == "." {
        return Err(format!("its installdir {installdir:?} is not a folder name"));
    }
    let name = app.str("name").filter(|n| !n.trim().is_empty()).unwrap_or(installdir).to_string();
    let steamapps = steamapps_of(library);
    let mut folders = vec![steamapps.join("common").join(installdir)];
    for extra in [
        steamapps.join("workshop").join("content").join(appid.to_string()),
        steamapps.join("shadercache").join(appid.to_string()),
        steamapps.join("compatdata").join(appid.to_string()),
    ] {
        if extra.is_dir() {
            folders.push(extra);
        }
    }
    Ok(Game {
        appid,
        name,
        installdir: installdir.to_string(),
        size: app.num("SizeOnDisk").unwrap_or(0),
        last_played: app.num("LastPlayed").filter(|&t| t > 0),
        state_flags: app.num("StateFlags").unwrap_or(0),
        library: library.to_path_buf(),
        folders,
    })
}

/// The `steamapps` folder of a library (`steamapps` on Linux, but any case
/// is taken).
fn steamapps_of(library: &Path) -> PathBuf {
    if let Ok(d) = std::fs::read_dir(library) {
        for e in d.flatten() {
            if e.file_name().to_string_lossy().eq_ignore_ascii_case("steamapps") {
                return e.path();
            }
        }
    }
    library.join("steamapps")
}

/// Whether `dir` (a `steamapps` folder) holds a game manifest.
fn holds_manifests(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|d| d.flatten().any(|e| is_manifest(&e.file_name().to_string_lossy())))
}

fn is_manifest(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower
        .strip_prefix("appmanifest_")
        .and_then(|r| r.strip_suffix(".acf"))
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// The games of a library (the folder holding `steamapps`), and the
/// manifests that could not be read.
pub(crate) fn library_games(library: &Path) -> (Vec<Game>, Vec<String>) {
    let steamapps = steamapps_of(library);
    let mut games = Vec::new();
    let mut errors = Vec::new();
    let Ok(dir) = std::fs::read_dir(&steamapps) else { return (games, errors) };
    let mut files: Vec<PathBuf> =
        dir.flatten().filter(|e| is_manifest(&e.file_name().to_string_lossy())).map(|e| e.path()).collect();
    files.sort();
    for f in files {
        let text = match std::fs::metadata(&f) {
            Ok(m) if m.len() > MAX_MANIFEST => Err("too big for a manifest".to_string()),
            Ok(_) => std::fs::read(&f).map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match text.and_then(|t| game_from_manifest(&t, library)) {
            // Steam keeps a manifest for a while after the game's folder
            // has gone; such a game is not on the drive.
            Ok(g) if g.folders[0].is_dir() => games.push(g),
            Ok(_) => {}
            Err(e) => errors.push(format!("{}: {e}", f.display())),
        }
    }
    (games, errors)
}

/// Steam libraries on the file system mounted at `root`: folders holding a
/// `steamapps` folder with game manifests, up to [`LIBRARY_DEPTH`] folders
/// deep, not following links.
pub(crate) fn find_libraries(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut listed = 0;
    // (folder, its depth): each folder listed is a possible library.
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), 0usize)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if listed >= MAX_FOLDERS_LISTED {
            break;
        }
        listed += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut subdirs = Vec::new();
        let mut library = false;
        for e in entries.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if !t.is_dir() || t.is_symlink() {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.eq_ignore_ascii_case("steamapps") {
                library |= holds_manifests(&e.path());
            } else if !skipped(&name) {
                subdirs.push(e.path());
            }
        }
        if library {
            // A library holds no other library.
            found.push(dir);
            continue;
        }
        if depth + 1 < LIBRARY_DEPTH {
            subdirs.sort();
            queue.extend(subdirs.into_iter().map(|d| (d, depth + 1)));
        }
    }
    found.sort();
    found
}

/// Folders of the system that hold no libraries.
fn skipped(name: &str) -> bool {
    name.starts_with('$')
        || name.eq_ignore_ascii_case("System Volume Information")
        || name == "lost+found"
        || name.starts_with(".Trash")
        || name == ".Spotlight-V100"
        || name == ".fseventsd"
}

/// A folder named on the command line as a library: the folder holding
/// `steamapps`, or `steamapps` itself.
fn library_arg(dir: &Path) -> Result<PathBuf, String> {
    // Absolute, but as written (no \\?\ prefix on Windows, links kept).
    let dir = std::path::absolute(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    let lib = if dir.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("steamapps")) {
        dir.parent().map(Path::to_path_buf).unwrap_or(dir)
    } else {
        dir
    };
    if !holds_manifests(&steamapps_of(&lib)) {
        return Err(format!("{} is not a Steam library: it has no steamapps folder with games", lib.display()));
    }
    Ok(lib)
}

// --------------------------------------------------------------- drives --

/// A drive being served and the Steam libraries on it.
pub(crate) struct DriveLibraries {
    /// The drive's name.
    pub drive: String,
    /// Where its file systems are mounted.
    pub mounted: Vec<String>,
    pub libraries: Vec<PathBuf>,
}

/// The drives to look at, with their libraries: the configuration's drive,
/// the installed drive named `drive`, or every installed drive being
/// served; plus `extra` libraries.
pub(crate) fn drive_libraries(
    cfg: Option<&Config>,
    drive: Option<&str>,
    extra: &[PathBuf],
) -> Result<Vec<DriveLibraries>, String> {
    let served = match cfg {
        Some(c) => vec![crate::drives::served_with(c)?],
        None => {
            let all = crate::drives::served()?;
            match drive {
                Some(name) => {
                    let d = all.into_iter().find(|d| d.name == name);
                    vec![d.ok_or_else(|| format!("no drive called {name} is being served"))?]
                }
                None if all.is_empty() && extra.is_empty() => {
                    return Err("no drive is being served (name one served from a console with -c FILE)".into())
                }
                None => all,
            }
        }
    };
    let mut out: Vec<DriveLibraries> = served
        .into_iter()
        .map(|d| {
            let mounted: Vec<String> = d.volumes.into_iter().map(|v| v.at).collect();
            let libraries = mounted.iter().flat_map(|at| find_libraries(Path::new(at))).collect();
            DriveLibraries { drive: d.name, mounted, libraries }
        })
        .collect();
    for dir in extra {
        let lib = library_arg(dir)?;
        if out.iter().any(|d| d.libraries.contains(&lib)) {
            continue;
        }
        // On the drive whose mount point holds it, if one does.
        let owner = out
            .iter_mut()
            .filter(|d| d.mounted.iter().any(|m| lib.starts_with(m)))
            .max_by_key(|d| d.mounted.iter().filter(|m| lib.starts_with(m)).map(|m| m.len()).max().unwrap_or(0));
        match owner {
            Some(d) => d.libraries.push(lib),
            None => out.push(DriveLibraries { drive: String::new(), mounted: Vec::new(), libraries: vec![lib] }),
        }
    }
    Ok(out)
}

/// Each drive's games, sorted: last played first, then by name.
fn games_of(drives: &[DriveLibraries]) -> (Vec<(usize, Game)>, Vec<String>) {
    let mut games = Vec::new();
    let mut errors = Vec::new();
    for (i, d) in drives.iter().enumerate() {
        for lib in &d.libraries {
            let (g, e) = library_games(lib);
            games.extend(g.into_iter().map(|g| (i, g)));
            errors.extend(e);
        }
    }
    games.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(b.1.last_played.unwrap_or(0).cmp(&a.1.last_played.unwrap_or(0)))
            .then(a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()))
    });
    (games, errors)
}

/// A name as people would type it: lower case, without ® and ™.
fn simple(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '®' | '™' | '©')).collect::<String>().trim().to_lowercase()
}

/// The game `which` names: its Steam app id, its name or its folder's name
/// (without case, and ® or ™), or a part of one of those names that only
/// one game has.
pub(crate) fn pick<'a>(games: &'a [Game], which: &str) -> Result<&'a Game, String> {
    let w = which.trim();
    if let Ok(id) = w.parse::<u64>() {
        if let Some(g) = games.iter().find(|g| g.appid == id) {
            return Ok(g);
        }
    }
    let s = simple(w);
    let exact: Vec<&Game> = games.iter().filter(|g| simple(&g.name) == s || simple(&g.installdir) == s).collect();
    let found = if exact.is_empty() {
        games.iter().filter(|g| simple(&g.name).contains(&s) || simple(&g.installdir).contains(&s)).collect()
    } else {
        exact
    };
    match found.as_slice() {
        [one] => Ok(one),
        [] => {
            let mut names: Vec<&str> = games.iter().map(|g| g.name.as_str()).collect();
            names.sort_by_key(|n| n.to_lowercase());
            Err(if names.is_empty() {
                format!("no Steam game called {which:?}: no Steam games were found on the drives")
            } else {
                let more = names.len().saturating_sub(12);
                names.truncate(12);
                format!(
                    "no Steam game called {which:?} on the drives (they hold {}{})",
                    names.join(", "),
                    if more > 0 { format!(" and {more} more") } else { String::new() }
                )
            })
        }
        many => Err(format!(
            "{which:?} could be {}: name one, or give its Steam app id",
            many.iter().map(|g| format!("{} ({})", g.name, g.appid)).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// The games `which` names, for `cachedisk prefetch --game`.
pub(crate) fn find_games(cfg: Option<&Config>, drive: Option<&str>, which: &[String]) -> Result<Vec<Game>, String> {
    let drives = drive_libraries(cfg, drive, &[])?;
    let (games, _) = games_of(&drives);
    let games: Vec<Game> = games.into_iter().map(|(_, g)| g).collect();
    let mut out: Vec<Game> = Vec::new();
    for w in which {
        let g = pick(&games, w)?;
        if !out.iter().any(|o| o.appid == g.appid && o.library == g.library) {
            out.push(g.clone());
        }
    }
    Ok(out)
}

// -------------------------------------------------------------- command --

struct Share {
    files: u64,
    folders: u64,
    bytes: u64,
    on_disk: u64,
    on_ssd: u64,
    read_files: u64,
    read_bytes: u64,
    errors: u64,
}

/// A drive's channel and what it said, to count with.
struct Counter {
    client: control::Client,
    unit: u64,
    size: u64,
}

/// `cachedisk games`.
pub fn games(args: &[String]) -> Result<(), String> {
    let mut config = None;
    let mut drive = None;
    let mut extra = Vec::new();
    let mut quick = false;
    let mut json = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-c" | "--config" => config = Some(PathBuf::from(value(&mut it, a)?)),
            "--drive" => drive = Some(value(&mut it, a)?.to_string()),
            "--library" => extra.push(PathBuf::from(value(&mut it, a)?)),
            "--quick" => quick = true,
            "--json" => json = true,
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            s => return Err(format!("unknown option {s:?}\n\n{HELP}")),
        }
    }
    let cfg = match &config {
        Some(p) => Some(Config::load(p)?),
        None => None,
    };
    let drives = drive_libraries(cfg.as_ref(), drive.as_deref(), &extra)?;
    let (games, errors) = games_of(&drives);

    // Sizes at once.
    if json {
        for (i, g) in &games {
            println!("{}", game_json(&drives[*i].drive, g));
        }
        for e in &errors {
            println!("{{\"event\":\"note\",\"text\":{}}}", json_str(&format!("a manifest could not be read: {e}")));
        }
    } else {
        for e in &errors {
            eprintln!("note: a manifest could not be read: {e}");
        }
    }
    let name_width = games.iter().map(|(_, g)| g.name.chars().count()).max().unwrap_or(0).min(40);
    let mut shown_drive = None;
    // The channel of the drive being looked at, and why it cannot count.
    let mut counter: Option<(PathBuf, Result<Counter, String>)> = None;
    for (i, g) in &games {
        let d = &drives[*i];
        if !json && shown_drive != Some(*i) {
            shown_drive = Some(*i);
            println!("{}", drive_heading(d, games.iter().filter(|(j, _)| j == i).count()));
        }
        let share = if quick {
            None
        } else {
            if counter.as_ref().map(|c| &c.0) != Some(&g.library) {
                counter = Some((g.library.clone(), open_counter(cfg.as_ref(), d, &g.library)));
                if let Some((_, Err(e))) = &counter {
                    if json {
                        println!(
                            "{{\"event\":\"note\",\"drive\":{},\"library\":{},\"text\":{}}}",
                            json_str(&d.drive),
                            json_str(&g.library.display().to_string()),
                            json_str(e)
                        );
                    } else {
                        eprintln!("note: {}: {e}", g.library.display());
                    }
                }
            }
            match counter.as_mut() {
                Some((_, Ok(c))) => match share_of(c, g) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        let msg = format!("{}: {e}", g.name);
                        if json {
                            println!("{{\"event\":\"note\",\"appid\":{},\"text\":{}}}", g.appid, json_str(&msg));
                        } else {
                            eprintln!("note: {msg}");
                        }
                        None
                    }
                },
                _ => None,
            }
        };
        if json {
            if let Some(s) = &share {
                println!("{}", share_json(g, s));
            }
        } else {
            println!("{}", game_line(g, share.as_ref(), name_width));
        }
    }
    if json {
        println!("{{\"event\":\"done\",\"games\":{}}}", games.len());
    } else if games.is_empty() {
        for d in &drives {
            println!("{}", drive_heading(d, 0));
        }
    }
    Ok(())
}

fn drive_heading(d: &DriveLibraries, n: usize) -> String {
    let on = if d.drive.is_empty() { String::new() } else { format!(" on {}", d.drive) };
    let at = if d.mounted.is_empty() { String::new() } else { format!(" ({})", d.mounted.join(", ")) };
    match (n, d.libraries.len()) {
        (_, 0) => {
            format!("No Steam library{on}{at}: none up to {LIBRARY_DEPTH} folders deep (name one with --library DIR)")
        }
        (0, _) => format!(
            "No Steam games{on}{at}, in {}",
            d.libraries.iter().map(|l| l.display().to_string()).collect::<Vec<_>>().join(", ")
        ),
        _ => format!(
            "Steam games{on}{at}, in {}:",
            d.libraries.iter().map(|l| l.display().to_string()).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn game_line(g: &Game, share: Option<&Share>, width: usize) -> String {
    let mut name: String = g.name.chars().take(width).collect();
    if g.name.chars().count() > width {
        name.pop();
        name.push('\u{2026}');
    }
    let pad = width.saturating_sub(name.chars().count());
    let size = share.map_or(g.size, |s| s.bytes.max(g.size));
    let mut line = format!("  {name}{}  {:>10}", " ".repeat(pad), control::human(size));
    if let Some(s) = share {
        match percent(s) {
            Some(p) => line += &format!("  {p:>3}% on the SSD"),
            None => line += "  (its blocks cannot be found on the disk)",
        }
    }
    if !g.installed() {
        line += "  (update pending)";
    }
    line
}

/// The share of a game's blocks on the SSD, in whole percent (99 until
/// every block is there).
fn percent(s: &Share) -> Option<u64> {
    if s.on_disk == 0 {
        return (s.read_files == 0).then_some(100);
    }
    let p = s.on_ssd * 100 / s.on_disk;
    Some(if p == 100 && s.on_ssd < s.on_disk { 99 } else { p })
}

fn game_json(drive: &str, g: &Game) -> String {
    format!(
        "{{\"event\":\"game\",\"drive\":{},\"library\":{},\"appid\":{},\"name\":{},\"installdir\":{},\"size\":{},\
         \"last_played\":{},\"installed\":{},\"state_flags\":{},\"folders\":[{}]}}",
        json_str(drive),
        json_str(&g.library.display().to_string()),
        g.appid,
        json_str(&g.name),
        json_str(&g.installdir),
        g.size,
        g.last_played.map_or("null".to_string(), |t| t.to_string()),
        g.installed(),
        g.state_flags,
        g.folders.iter().map(|f| json_str(&f.display().to_string())).collect::<Vec<_>>().join(",")
    )
}

fn share_json(g: &Game, s: &Share) -> String {
    format!(
        "{{\"event\":\"share\",\"library\":{},\"appid\":{},\"files\":{},\"folders\":{},\"bytes\":{},\"on_disk\":{},\
         \"on_ssd\":{},\"read_files\":{},\"read_bytes\":{},\"errors\":{}}}",
        json_str(&g.library.display().to_string()),
        g.appid,
        s.files,
        s.folders,
        s.bytes,
        s.on_disk,
        s.on_ssd,
        s.read_files,
        s.read_bytes,
        s.errors
    )
}

/// The channel of the drive holding `library`, to count with.
fn open_counter(cfg: Option<&Config>, d: &DriveLibraries, library: &Path) -> Result<Counter, String> {
    let vol = volume_of(library)?;
    if let Some(why) = &vol.unmappable {
        return Err(format!("how much is on the SSD cannot be found: {why}"));
    }
    let serial = match &vol.disk {
        Disk::Serial(s) => Some(s.as_str()),
        Disk::Other(what) => return Err(format!("it is on {what}, not on a drive cachedisk serves")),
        Disk::Unknown => None,
    };
    let name = (!d.drive.is_empty()).then_some(d.drive.as_str());
    let (_, client) = prefetch::connect(cfg, name, serial)?;
    let unit = num(&client.hello, "unit").unwrap_or(64 << 10);
    let size = num(&client.hello, "size").unwrap_or(u64::MAX);
    let _ = field(&client.hello, "name").map(decode);
    Ok(Counter { client, unit, size })
}

/// How much of the game is on the SSD: its files walked and mapped, and the
/// ranges counted by the drive.
fn share_of(c: &mut Counter, g: &Game) -> Result<Share, String> {
    let vol = volume_of(&g.library)?;
    let w = prefetch::walk(&vol, &g.folders, &mut |_| {});
    let ranges = prefetch::prepare(w.ranges.clone(), c.unit, c.size);
    let count = c.client.ask_ranges("count", &ranges)?;
    Ok(Share {
        files: w.files,
        folders: w.folders,
        bytes: w.bytes,
        on_disk: num(&count, "bytes").unwrap_or(0),
        on_ssd: num(&count, "on_ssd").unwrap_or(0),
        read_files: w.read.len() as u64,
        read_bytes: w.read.iter().map(|r| r.1).sum(),
        errors: w.errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"
"AppState"
{
	"appid"		"1938090"
	"universe"		"1"
	"LauncherPath"		"C:\\Program Files (x86)\\Steam\\steam.exe"
	"name"		"Call of Duty®"
	"StateFlags"		"4"
	"installdir"		"Call of Duty HQ"
	"LastUpdated"		"1796000000"
	"LastPlayed"		"1797000000"
	"SizeOnDisk"		"166106710016"
	"InstalledDepots"
	{
		"1938091"
		{
			"manifest"		"123"
			"size"		"100"
		}
	}
	// A comment, and a word without quotes.
	"UserConfig" { language english }
}
"#;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cachedisk-games-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn key_values_are_read() {
        let kv = parse_kv(MANIFEST).unwrap();
        let app = kv.get("appstate").unwrap();
        assert_eq!(app.num("APPID"), Some(1_938_090));
        assert_eq!(app.str("LauncherPath"), Some(r"C:\Program Files (x86)\Steam\steam.exe"));
        assert_eq!(app.get("InstalledDepots").unwrap().get("1938091").unwrap().num("size"), Some(100));
        assert_eq!(app.get("UserConfig").unwrap().str("language"), Some("english"));
        assert_eq!(parse_kv("\"a\" \"x\\\"y\\n\"").unwrap().str("a"), Some("x\"y\n"));
        assert_eq!(parse_kv("\u{feff}\"a\" \"1\"").unwrap().num("a"), Some(1));
        for bad in ["\"a\" {", "\"a\"", "}", "\"a\" \"b", "{ }", &"\"a\" {".repeat(40)] {
            assert!(parse_kv(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_manifest_names_the_game_and_its_folders() {
        let lib = temp("manifest");
        std::fs::create_dir_all(lib.join("steamapps/common/Call of Duty HQ")).unwrap();
        std::fs::create_dir_all(lib.join("steamapps/shadercache/1938090")).unwrap();
        let g = game_from_manifest(MANIFEST, &lib).unwrap();
        assert_eq!((g.appid, g.name.as_str(), g.installdir.as_str()), (1_938_090, "Call of Duty®", "Call of Duty HQ"));
        assert_eq!((g.size, g.last_played, g.installed()), (166_106_710_016, Some(1_797_000_000), true));
        assert_eq!(
            g.folders,
            vec![lib.join("steamapps/common/Call of Duty HQ"), lib.join("steamapps/shadercache/1938090")]
        );
        let escape = MANIFEST.replace("\"Call of Duty HQ\"", "\"..\\\\..\"");
        assert!(game_from_manifest(&escape, &lib).is_err());
        assert!(game_from_manifest("\"AppState\" { \"name\" \"x\" }", &lib).is_err());
        std::fs::remove_dir_all(&lib).unwrap();
    }

    fn library(root: &Path, games: &[(u64, &str, &str, u64)]) {
        let apps = root.join("steamapps");
        std::fs::create_dir_all(&apps).unwrap();
        for (id, name, dir, played) in games {
            std::fs::create_dir_all(apps.join("common").join(dir)).unwrap();
            std::fs::write(apps.join("common").join(dir).join("game.bin"), vec![7u8; 5000]).unwrap();
            std::fs::write(
                apps.join(format!("appmanifest_{id}.acf")),
                format!(
                    "\"AppState\"\n{{\n\t\"appid\"\t\t\"{id}\"\n\t\"name\"\t\t\"{name}\"\n\t\"installdir\"\t\t\"{dir}\"\n\
                     \t\"StateFlags\"\t\t\"4\"\n\t\"SizeOnDisk\"\t\t\"5000\"\n\t\"LastPlayed\"\t\t\"{played}\"\n}}\n"
                ),
            )
            .unwrap();
        }
    }

    #[test]
    fn libraries_are_found_up_to_three_folders_deep() {
        let root = temp("find");
        library(&root.join("SteamLibrary"), &[(10, "Counter-Strike", "Half-Life", 5)]);
        library(&root.join("Games/Steam Stuff"), &[(20, "Two", "Two", 0)]);
        // Too deep, a steamapps folder without games, and a link.
        library(&root.join("a/b/c"), &[(30, "Deep", "Deep", 0)]);
        std::fs::create_dir_all(root.join("Empty/steamapps")).unwrap();
        std::fs::create_dir_all(root.join("$RECYCLE.BIN/x")).unwrap();
        library(&root.join("$RECYCLE.BIN/x"), &[(40, "Binned", "Binned", 0)]);
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("SteamLibrary"), root.join("linked")).unwrap();
        assert_eq!(find_libraries(&root), vec![root.join("Games/Steam Stuff"), root.join("SteamLibrary")]);
        // The library itself, or its steamapps folder.
        assert_eq!(library_arg(&root.join("a/b/c/steamapps")).unwrap(), root.join("a/b/c"));
        assert!(library_arg(&root.join("Empty")).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn games_are_listed_last_played_first_and_picked_by_name_or_id() {
        let root = temp("pick");
        let lib = root.join("SteamLibrary");
        library(&lib, &[(10, "Alpha™", "Alpha", 100), (20, "Beta Game", "beta", 300), (30, "Beta Two", "b2", 0)]);
        // A manifest whose game folder has gone, and one that is not Steam's.
        std::fs::write(
            lib.join("steamapps/appmanifest_99.acf"),
            "\"AppState\" { \"appid\" \"99\" \"installdir\" \"Gone\" }",
        )
        .unwrap();
        std::fs::write(lib.join("steamapps/appmanifest_98.acf"), "\"AppState\" {").unwrap();
        std::fs::write(lib.join("steamapps/appmanifest_x.acf"), "nonsense").unwrap();
        let drives = vec![DriveLibraries { drive: "games".into(), mounted: vec![], libraries: vec![lib.clone()] }];
        let (games, errors) = games_of(&drives);
        let names: Vec<&str> = games.iter().map(|(_, g)| g.name.as_str()).collect();
        assert_eq!(names, ["Beta Game", "Alpha™", "Beta Two"]);
        assert_eq!(errors.len(), 1, "{errors:?}");
        let games: Vec<Game> = games.into_iter().map(|(_, g)| g).collect();
        assert_eq!(pick(&games, "20").unwrap().name, "Beta Game");
        assert_eq!(pick(&games, "alpha").unwrap().appid, 10);
        assert_eq!(pick(&games, "ALPHA™").unwrap().appid, 10);
        assert_eq!(pick(&games, "b2").unwrap().appid, 30);
        assert_eq!(pick(&games, "beta game").unwrap().appid, 20);
        // A folder's name, whole, beats parts of names.
        assert_eq!(pick(&games, "Beta").unwrap().appid, 20);
        let e = pick(&games, "bet").unwrap_err();
        assert!(e.contains("Beta Game (20)") && e.contains("Beta Two (30)"), "{e}");
        let e = pick(&games, "Gamma").unwrap_err();
        assert!(e.contains("Alpha™, Beta Game, Beta Two"), "{e}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn shares_are_whole_percents_and_100_only_when_all_is_there() {
        let s = |on_disk, on_ssd, read_files| Share {
            files: 1,
            folders: 1,
            bytes: 0,
            on_disk,
            on_ssd,
            read_files,
            read_bytes: 0,
            errors: 0,
        };
        assert_eq!(percent(&s(1000, 0, 0)), Some(0));
        assert_eq!(percent(&s(1000, 415, 0)), Some(41));
        assert_eq!(percent(&s(100_000, 99_999, 0)), Some(99));
        assert_eq!(percent(&s(1000, 1000, 0)), Some(100));
        assert_eq!(percent(&s(0, 0, 0)), Some(100));
        assert_eq!(percent(&s(0, 0, 3)), None);
    }
}
