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
use crate::control::{human, num, Client};
use crate::fsmap::volume_of;
use crate::prefetch::{self, Event};
use crate::value;
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::fs;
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

/// `G:\SteamLibrary\steamapps` is 2 folders deep.
const LIBRARY_DEPTH: usize = 3;
/// For each file system.
const MAX_FOLDERS_LISTED: usize = 20_000;
/// In bytes.
const MAX_MANIFEST: u64 = 1 << 20;

/// A value in Valve's KeyValues text format, which `.acf` files are in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kv {
    Str(String),
    Block(Vec<(String, Kv)>),
}

impl Kv {
    /// Names compare without case.
    pub(crate) fn get(&self, key: &str) -> Option<&Kv> {
        let Kv::Block(items) = self else { return None };
        items.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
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

/// Reads `"key" "value"` and `"key" { ... }`, also with unquoted words and `//` comments.
pub(crate) fn parse_kv(text: &str) -> Result<Kv, String> {
    let mut p = Parser { rest: text, line: 1 };
    p.block(0).map_err(|e| format!("line {}: {e}", p.line))
}

enum Token {
    Text(String),
    Open,
    Close,
    End,
}

struct Parser<'a> {
    rest: &'a str,
    line: usize,
}

impl Parser<'_> {
    fn char(&mut self) -> Option<char> {
        let mut chars = self.rest.chars();
        let c = chars.next();
        self.rest = chars.as_str();
        c
    }

    fn token(&mut self) -> Result<Token, String> {
        loop {
            let from = self.rest;
            match self.char() {
                None => return Ok(Token::End),
                Some('\n') => self.line += 1,
                Some(c) if c.is_whitespace() || c == '\u{feff}' => {}
                Some('{') => return Ok(Token::Open),
                Some('}') => return Ok(Token::Close),
                Some('"') => return self.quoted().map(Token::Text),
                Some('/') if self.rest.starts_with('/') => {
                    self.rest = self.rest.find('\n').map_or("", |end| &self.rest[end..]);
                }
                Some(_) => {
                    let ends = |c: char| c.is_whitespace() || matches!(c, '{' | '}' | '"');
                    let (word, rest) = from.split_at(from.find(ends).unwrap_or(from.len()));
                    self.rest = rest;
                    return Ok(Token::Text(word.into()));
                }
            }
        }
    }

    /// The rest of a string whose first quote was read.
    fn quoted(&mut self) -> Result<String, String> {
        let mut s = String::new();
        loop {
            let c = match self.char() {
                Some('"') => return Ok(s),
                Some('\\') => self.char().map(|c| match c {
                    'n' => '\n',
                    't' => '\t',
                    c => c,
                }),
                Some('\n') => {
                    self.line += 1;
                    Some('\n')
                }
                c => c,
            };
            s.push(c.ok_or("a quoted string does not end")?);
        }
    }

    fn block(&mut self, depth: usize) -> Result<Kv, String> {
        if depth > 32 {
            return Err("blocks nested too deep".into());
        }
        let mut items = Vec::new();
        loop {
            let key = match self.token()? {
                Token::Text(key) => key,
                Token::Open => return Err("a block without a name".into()),
                Token::End if depth > 0 => return Err("a block does not end".into()),
                Token::Close if depth == 0 => return Err("a block ends that did not start".into()),
                Token::End | Token::Close => return Ok(Kv::Block(items)),
            };
            let value = match self.token()? {
                Token::Text(v) => Kv::Str(v),
                Token::Open => self.block(depth + 1)?,
                Token::Close | Token::End => return Err(format!("{key:?} has no value")),
            };
            items.push((key, value));
        }
    }
}

/// An installed Steam game, as its manifest describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Game {
    pub appid: u64,
    pub name: String,
    /// Under `steamapps/common`.
    pub installdir: String,
    /// In bytes, as Steam says.
    pub size: u64,
    /// In Unix seconds.
    pub last_played: Option<u64>,
    /// Bits: 4 is installed, 2 an update is due, 1024 one is under way.
    pub state_flags: u64,
    /// The folder holding `steamapps`.
    pub library: PathBuf,
    /// The game's own, then those that exist of its workshop items, shader cache and Proton prefix.
    pub folders: Vec<PathBuf>,
}

impl Game {
    pub(crate) fn installed(&self) -> bool {
        self.state_flags & 4 != 0
    }
}

pub(crate) fn game_from_manifest(text: &str, library: &Path) -> Result<Game, String> {
    let kv = parse_kv(text)?;
    let app = kv.get("AppState").ok_or("it has no AppState")?;
    let appid = app.num("appid").ok_or("it has no appid")?;
    let installdir = app.str("installdir").filter(|d| !d.is_empty()).ok_or("it names no installdir")?;
    // Such a name could lead out of the library.
    if installdir.contains(['/', '\\']) || matches!(installdir, "." | "..") {
        return Err(format!("its installdir {installdir:?} is not a folder name"));
    }
    let steamapps = steamapps_of(library);
    let extras = ["workshop/content", "shadercache", "compatdata"].map(|kind| {
        let kind: PathBuf = kind.split('/').collect();
        steamapps.join(kind).join(appid.to_string())
    });
    let mut folders = vec![steamapps.join("common").join(installdir)];
    folders.extend(extras.into_iter().filter(|dir| dir.is_dir()));
    Ok(Game {
        appid,
        name: app.str("name").filter(|n| !n.trim().is_empty()).unwrap_or(installdir).into(),
        installdir: installdir.into(),
        size: app.num("SizeOnDisk").unwrap_or(0),
        last_played: app.num("LastPlayed").filter(|&t| t > 0),
        state_flags: app.num("StateFlags").unwrap_or(0),
        library: library.into(),
        folders,
    })
}

fn is_steamapps(name: &str) -> bool {
    name.eq_ignore_ascii_case("steamapps")
}

/// The folder's entries with their names; none if it cannot be read.
fn entries(dir: &Path) -> impl Iterator<Item = (String, fs::DirEntry)> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|e| (e.file_name().to_string_lossy().into_owned(), e))
}

fn steamapps_of(library: &Path) -> PathBuf {
    let found = entries(library).find(|(name, _)| is_steamapps(name));
    found.map_or_else(|| library.join("steamapps"), |(_, e)| e.path())
}

/// The game manifests in a `steamapps` folder.
fn manifests(steamapps: &Path) -> impl Iterator<Item = PathBuf> {
    let is_manifest = |name: &str| {
        let name = name.to_ascii_lowercase();
        let id = name.strip_prefix("appmanifest_").and_then(|rest| rest.strip_suffix(".acf"));
        id.is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    };
    entries(steamapps).filter(move |(name, _)| is_manifest(name)).map(|(_, e)| e.path())
}

/// The games of a library, and what is wrong with the manifests that could not be read.
pub(crate) fn library_games(library: &Path) -> (Vec<Game>, Vec<String>) {
    let (mut games, mut errors) = (Vec::new(), Vec::new());
    let mut files: Vec<PathBuf> = manifests(&steamapps_of(library)).collect();
    files.sort();
    let read = |file: &Path| {
        if fs::metadata(file).map_err(|e| e.to_string())?.len() > MAX_MANIFEST {
            return Err("too big for a manifest".into());
        }
        let text = fs::read(file).map_err(|e| e.to_string())?;
        game_from_manifest(&String::from_utf8_lossy(&text), library)
    };
    for f in files {
        match read(&f) {
            Ok(g) if g.folders[0].is_dir() => games.push(g),
            // Steam keeps a manifest for a while after the game's folder has gone.
            Ok(_) => {}
            Err(e) => errors.push(format!("{}: {e}", f.display())),
        }
    }
    (games, errors)
}

/// The Steam libraries that have games on the file system mounted at `root`. Does not follow links.
pub(crate) fn find_libraries(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut queue = VecDeque::from([(root.to_path_buf(), 1)]);
    for _ in 0..MAX_FOLDERS_LISTED {
        let Some((dir, depth)) = queue.pop_front() else { break };
        let folders = entries(&dir).filter(|(_, e)| e.file_type().is_ok_and(|t| t.is_dir()));
        let (steamapps, mut others): (Vec<_>, Vec<_>) =
            folders.map(|(name, e)| (name, e.path())).partition(|(name, _)| is_steamapps(name));
        if steamapps.iter().any(|(_, path)| manifests(path).next().is_some()) {
            // A library holds no other library.
            found.push(dir);
        } else if depth < LIBRARY_DEPTH {
            others.retain(|(name, _)| !is_system_folder(name));
            others.sort();
            queue.extend(others.into_iter().map(|(_, path)| (path, depth + 1)));
        }
    }
    found.sort();
    found
}

fn is_system_folder(name: &str) -> bool {
    name.starts_with('$')
        || name.starts_with(".Trash")
        || name.eq_ignore_ascii_case("System Volume Information")
        || ["lost+found", ".Spotlight-V100", ".fseventsd"].contains(&name)
}

/// The library that `dir` is, or is the `steamapps` folder of.
fn library_arg(dir: &Path) -> Result<PathBuf, String> {
    // Unlike a canonical path it has no \\?\ prefix on Windows, and keeps links.
    let mut dir = std::path::absolute(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    if dir.file_name().is_some_and(|n| is_steamapps(&n.to_string_lossy())) {
        dir.pop();
    }
    if manifests(&steamapps_of(&dir)).next().is_none() {
        return Err(format!("{} is not a Steam library: it has no steamapps folder with games", dir.display()));
    }
    Ok(dir)
}

/// The Steam libraries on a drive being served.
pub(crate) struct DriveLibraries {
    /// "" for libraries that are on none of the drives.
    pub drive: String,
    /// Its mount points.
    pub mounted: Vec<String>,
    pub libraries: Vec<PathBuf>,
}

/// Of the configuration's drive, or else the installed drive called `drive`, or else every installed drive
/// being served; and the `extra` libraries.
pub(crate) fn drive_libraries(
    cfg: Option<&Config>,
    drive: Option<&str>,
    extra: &[PathBuf],
) -> Result<Vec<DriveLibraries>, String> {
    let mut served = match cfg {
        Some(cfg) => vec![crate::drives::served_with(cfg)?],
        None => crate::drives::served()?,
    };
    if cfg.is_none() {
        if let Some(name) = drive {
            served.retain(|d| d.name == name);
            served.truncate(1);
            if served.is_empty() {
                return Err(format!("no drive called {name} is being served"));
            }
        } else if served.is_empty() && extra.is_empty() {
            return Err("no drive is being served (name one served from a console with -c FILE)".into());
        }
    }
    let libraries = |d: crate::drives::Served| {
        let mounted: Vec<String> = d.volumes.into_iter().map(|v| v.at).collect();
        let libraries = mounted.iter().flat_map(|at| find_libraries(Path::new(at))).collect();
        DriveLibraries { drive: d.name, mounted, libraries }
    };
    let mut out: Vec<_> = served.into_iter().map(libraries).collect();
    for dir in extra {
        let library = library_arg(dir)?;
        if out.iter().any(|d| d.libraries.contains(&library)) {
            continue;
        }
        // The length of the longest mount point that holds it: that drive has it.
        let holds = |d: &DriveLibraries| d.mounted.iter().filter(|m| library.starts_with(m)).map(String::len).max();
        match out.iter_mut().max_by_key(|d| holds(d)).filter(|d| holds(d).is_some()) {
            Some(d) => d.libraries.push(library),
            None => out.push(DriveLibraries { drive: String::new(), mounted: Vec::new(), libraries: vec![library] }),
        }
    }
    Ok(out)
}

/// The games with the indexes of their drives, by drive, last played first; and [`library_games`]' errors.
fn games_of(drives: &[DriveLibraries]) -> (Vec<(usize, Game)>, Vec<String>) {
    let (mut games, mut errors) = (Vec::new(), Vec::new());
    for (i, d) in drives.iter().enumerate() {
        for library in &d.libraries {
            let (found, bad) = library_games(library);
            games.extend(found.into_iter().map(|g| (i, g)));
            errors.extend(bad);
        }
    }
    games.sort_by_cached_key(|(i, g)| (*i, Reverse(g.last_played), g.name.to_lowercase()));
    (games, errors)
}

/// A name as people would type it.
fn simple(s: &str) -> String {
    s.replace(['®', '™', '©'], "").trim().to_lowercase()
}

/// The game with this Steam app id, or this name or folder, or else the only one with it as a part of those.
pub(crate) fn pick<'a>(games: &'a [Game], which: &str) -> Result<&'a Game, String> {
    let id = which.trim().parse().ok();
    if let Some(g) = games.iter().find(|g| Some(g.appid) == id) {
        return Ok(g);
    }
    let want = simple(which);
    let matching = |is: fn(&str, &str) -> bool| -> Vec<&Game> {
        games.iter().filter(|g| is(&simple(&g.name), &want) || is(&simple(&g.installdir), &want)).collect()
    };
    let mut found = matching(|name, want| name == want);
    if found.is_empty() {
        found = matching(|name, want| name.contains(want));
    }
    if let [one] = found[..] {
        return Ok(one);
    }
    if !found.is_empty() {
        let found: Vec<_> = found.iter().map(|g| format!("{} ({})", g.name, g.appid)).collect();
        return Err(format!("{which:?} could be {}: name one, or give its Steam app id", found.join(", ")));
    }
    if games.is_empty() {
        return Err(format!("no Steam game called {which:?}: no Steam games were found on the drives"));
    }
    let mut names: Vec<&str> = games.iter().map(|g| g.name.as_str()).collect();
    names.sort_by_key(|n| n.to_lowercase());
    let (shown, more) = names.split_at(names.len().min(12));
    let more = if more.is_empty() { String::new() } else { format!(" and {} more", more.len()) };
    Err(format!("no Steam game called {which:?} on the drives (they hold {}{more})", shown.join(", ")))
}

pub(crate) fn find_games(cfg: Option<&Config>, drive: Option<&str>, which: &[String]) -> Result<Vec<Game>, String> {
    let (games, _) = games_of(&drive_libraries(cfg, drive, &[])?);
    let games: Vec<Game> = games.into_iter().map(|(_, g)| g).collect();
    let mut out: Vec<Game> = Vec::new();
    for w in which {
        let g = pick(&games, w)?;
        if !out.iter().any(|o| (o.appid, &o.library) == (g.appid, &g.library)) {
            out.push(g.clone());
        }
    }
    Ok(out)
}

/// How much of a game is on the SSD, in bytes but for the counts of files, folders and errors.
struct Share {
    files: u64,
    folders: u64,
    bytes: u64,
    on_disk: u64,
    on_ssd: u64,
    /// Files whose blocks cannot be found on the disk.
    read_files: u64,
    read_bytes: u64,
    errors: u64,
}

pub fn games(args: &[String]) -> Result<(), String> {
    let (mut config, mut drive, mut extra) = (None, None, Vec::new());
    let (mut quick, mut json) = (false, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-c" | "--config" => config = Some(Path::new(value(&mut it, a)?)),
            "--drive" => drive = Some(value(&mut it, a)?),
            "--library" => extra.push(value(&mut it, a)?.into()),
            "--quick" => quick = true,
            "--json" => json = true,
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            _ => return Err(format!("unknown option {a:?}\n\n{HELP}")),
        }
    }
    let cfg = config.map(Config::load).transpose()?;
    let drives = drive_libraries(cfg.as_ref(), drive, &extra)?;
    let (games, errors) = games_of(&drives);
    // `event` and `text` go to programs, `line` to people.
    let note = |event: Event, text: &str, line: &str| {
        if json {
            println!("{}", event.text("text", text).end());
        } else {
            eprintln!("note: {line}");
        }
    };

    // The sizes at once: the shares take a walk of each game's files.
    if json {
        for (i, g) in &games {
            println!("{}", game_json(&drives[*i].drive, g));
        }
    }
    for e in &errors {
        let text = format!("a manifest could not be read: {e}");
        note(Event::new("note"), &text, &text);
    }
    let width = games.iter().map(|(_, g)| g.name.chars().count()).max().unwrap_or(0).min(40);
    let mut shown = None;
    // The library being looked at, and the channel of its drive, if that can count.
    let mut counter: Option<(&Path, Option<Client>)> = None;
    for (i, g) in &games {
        let d = &drives[*i];
        if !json && shown != Some(i) {
            shown = Some(i);
            println!("{}", drive_heading(d, games.iter().filter(|(j, _)| j == i).count()));
        }
        if !quick && counter.as_ref().map(|c| c.0) != Some(g.library.as_path()) {
            let client = open_counter(cfg.as_ref(), d, &g.library).map_err(|e| {
                let library = g.library.display().to_string();
                let event = Event::new("note").text("drive", &d.drive).text("library", &library);
                note(event, &e, &format!("{library}: {e}"));
            });
            counter = Some((&g.library, client.ok()));
        }
        let client = counter.as_mut().and_then(|c| c.1.as_mut());
        let share = client.and_then(|c| {
            let failed = |e| {
                let text = format!("{}: {e}", g.name);
                note(Event::new("note").add("appid", g.appid), &text, &text);
            };
            share_of(c, g).map_err(failed).ok()
        });
        match &share {
            _ if !json => println!("{}", game_line(g, share.as_ref(), width)),
            Some(s) => println!("{}", share_json(g, s)),
            None => {}
        }
    }
    if json {
        println!("{}", Event::new("done").add("games", games.len()).end());
    } else if games.is_empty() {
        for d in &drives {
            println!("{}", drive_heading(d, 0));
        }
    }
    Ok(())
}

/// Goes above the drive's `n` games.
fn drive_heading(d: &DriveLibraries, n: usize) -> String {
    let mut place = String::new();
    if !d.drive.is_empty() {
        place += &format!(" on {}", d.drive);
    }
    if !d.mounted.is_empty() {
        place += &format!(" ({})", d.mounted.join(", "));
    }
    if d.libraries.is_empty() {
        let none = format!("none up to {LIBRARY_DEPTH} folders deep (name one with --library DIR)");
        return format!("No Steam library{place}: {none}");
    }
    let libraries: Vec<_> = d.libraries.iter().map(|l| l.display().to_string()).collect();
    let (what, end) = if n == 0 { ("No Steam", "") } else { ("Steam", ":") };
    format!("{what} games{place}, in {}{end}", libraries.join(", "))
}

/// `width`: of the name, in characters.
fn game_line(g: &Game, share: Option<&Share>, width: usize) -> String {
    let mut name = g.name.clone();
    if name.chars().count() > width {
        name = name.chars().take(width.saturating_sub(1)).chain(['\u{2026}']).collect();
    }
    let size = share.map_or(0, |s| s.bytes).max(g.size);
    let on_ssd = match share.map(percent) {
        None => String::new(),
        Some(Some(p)) => format!("  {p:>3}% on the SSD"),
        Some(None) => "  (its blocks cannot be found on the disk)".into(),
    };
    let pending = if g.installed() { "" } else { "  (update pending)" };
    format!("  {name:<width$}  {:>10}{on_ssd}{pending}", human(size))
}

/// Rounded down: 100 only when every block is there. `None`: the blocks cannot be found.
fn percent(s: &Share) -> Option<u64> {
    let nothing = if s.read_files == 0 { Some(100) } else { None };
    (s.on_ssd * 100).checked_div(s.on_disk).or(nothing)
}

fn game_json(drive: &str, g: &Game) -> String {
    let folders: Vec<_> = g.folders.iter().map(|f| prefetch::json_str(&f.display().to_string())).collect();
    let e = Event::new("game").text("drive", drive).text("library", &g.library.display().to_string());
    let e = e.add("appid", g.appid).text("name", &g.name).text("installdir", &g.installdir).add("size", g.size);
    let e = e.add("last_played", g.last_played.map_or("null".into(), |t| t.to_string()));
    let e = e.add("installed", g.installed()).add("state_flags", g.state_flags);
    e.add("folders", format!("[{}]", folders.join(","))).end()
}

fn share_json(g: &Game, s: &Share) -> String {
    let e = Event::new("share").text("library", &g.library.display().to_string()).add("appid", g.appid);
    let e = e.add("files", s.files).add("folders", s.folders).add("bytes", s.bytes);
    let e = e.add("on_disk", s.on_disk).add("on_ssd", s.on_ssd);
    e.add("read_files", s.read_files).add("read_bytes", s.read_bytes).add("errors", s.errors).end()
}

fn open_counter(cfg: Option<&Config>, d: &DriveLibraries, library: &Path) -> Result<Client, String> {
    let vol = volume_of(library)?;
    if let Some(why) = &vol.unmappable {
        return Err(format!("how much is on the SSD cannot be found: {why}"));
    }
    let serial = vol.serial().map_err(|e| format!("it is {e}"))?;
    let drive = Some(d.drive.as_str()).filter(|name| !name.is_empty());
    Ok(prefetch::connect(cfg, drive, serial)?.1)
}

fn share_of(c: &mut Client, g: &Game) -> Result<Share, String> {
    let w = prefetch::walk(&volume_of(&g.library)?, &g.folders, &mut |_| {});
    let (_, counted) = prefetch::count(c, w.ranges)?;
    let bytes = |key| num(&counted, key).unwrap_or(0);
    Ok(Share {
        files: w.files,
        folders: w.folders,
        bytes: w.bytes,
        on_disk: bytes("bytes"),
        on_ssd: bytes("on_ssd"),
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
