//! What the app knows about drives and disks: read from `cachedisk drives
//! --json`, `cachedisk local-disks --json` and the drives' status files.

use serde::Deserialize;
use std::collections::BTreeMap;

/// `cachedisk drives --json`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct DriveList {
    pub drives: Vec<DriveInfo>,
    /// The drives set up while cachedisk was called nasdisk (up to 0.2),
    /// which `cachedisk migrate` moves: their names. Older cachedisk
    /// programs do not say.
    #[serde(default)]
    pub nasdisk_drives: Vec<String>,
}

/// One drive installed as a service.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct DriveInfo {
    pub name: String,
    /// The Windows service, systemd unit or launchd label.
    pub service: String,
    /// running, stopped, starting, stopping, failed or unknown.
    pub service_state: String,
    pub pid: Option<u32>,
    pub start_at_boot: Option<bool>,
    /// Whether this account mounts and unmounts it without administrator
    /// rights (older cachedisk programs do not say: they need them).
    pub mount_without_admin: bool,
    /// The configuration file.
    pub config: Option<String>,
    /// Why the configuration could not be read (on Windows only
    /// administrators can read it).
    pub config_error: Option<String>,
    pub settings: Option<Settings>,
    pub status_path: Option<String>,
    #[serde(deserialize_with = "status_map")]
    pub status: Option<Status>,
    pub status_error: Option<String>,
    pub status_age_seconds: Option<u64>,
    pub volumes: Vec<Volume>,
}

impl DriveInfo {
    /// What the drive's backend calls its volume, and the volume in a few
    /// words ("NAS volume", "iqn.2005-10.org.freenas.ctl:games at
    /// nas.lan:3260"), from the configuration or, where only administrators
    /// can read that, the status file. Programs before backends (up to 0.4)
    /// say neither.
    pub fn volume(&self) -> Option<(String, String)> {
        let from = |noun: &Option<String>, about: &Option<String>, id: &Option<String>| {
            let about = about.clone().or_else(|| id.clone())?;
            Some((noun.clone().unwrap_or_else(|| "volume".into()), about))
        };
        let settings = self.settings.as_ref().and_then(|s| from(&s.noun, &s.volume_about, &s.volume));
        settings.or_else(|| self.status.as_ref().and_then(|s| from(&s.noun, &s.volume_about, &s.volume)))
    }

    /// What its messages call the place its volume is on: "NAS", "disk"
    /// ("everything is on the disk"). Programs before backends (up to 0.4)
    /// do not say: theirs is a NAS.
    pub fn place(&self) -> &str {
        let settings = self.settings.as_ref().and_then(|s| s.place.as_deref());
        settings.or_else(|| self.status.as_ref().and_then(|s| s.place.as_deref())).unwrap_or("NAS")
    }

    /// The drive's backend (`iscsi`, `disk`), where the program says.
    pub fn backend(&self) -> Option<&str> {
        let settings = self.settings.as_ref().and_then(|s| s.backend.as_deref());
        settings.or_else(|| self.status.as_ref().and_then(|s| s.backend.as_deref()))
    }
}

/// The configuration's settings, when it could be read.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// The backend (`iscsi`, `disk`) and the volume's ID within it.
    pub backend: Option<String>,
    pub volume: Option<String>,
    /// The volume in a few words, and what the backend calls it and the
    /// place it is on ("NAS volume", "NAS"; "disk partition", "disk").
    pub volume_about: Option<String>,
    pub noun: Option<String>,
    pub place: Option<String>,
    pub cache_path: Option<String>,
    pub cache_size_bytes: Option<u64>,
    pub log_size_bytes: Option<u64>,
}

/// A mounted file system of a drive.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Volume {
    /// `G:\`, `/mnt/data`.
    pub at: String,
    pub label: Option<String>,
    pub file_system: Option<String>,
    pub size_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
}

/// `cachedisk local-disks --json`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct LocalDiskList {
    pub disks: Vec<LocalDisk>,
}

/// A file system on this computer's own disks where a cache could go.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct LocalDisk {
    /// `C:\`, `/`, `/Volumes/Fast`.
    pub root: String,
    pub label: String,
    pub file_system: String,
    pub size_bytes: u64,
    pub free_bytes: u64,
    pub device: String,
    pub model: String,
    /// NVMe, SATA, USB, ...
    pub bus: String,
    /// ssd, hdd or unknown.
    pub kind: String,
    /// Why a cache should not go here, if it should not.
    pub unsuitable: Option<String>,
}

/// What a drive's status file says (rewritten every second while the
/// drive is served).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// starting, waiting for the NAS volume, serving, detaching, stopping
    /// or stopped.
    pub state: String,
    /// `up`, `down for 12 s (...)` or `fenced (...)`.
    pub nas: Option<String>,
    /// What the computer sees: `logged in, disk 5`, `/dev/nbd0 mounted at
    /// /mnt/data`.
    pub drive: Option<String>,
    pub cache_path: Option<String>,
    /// The backend (`iscsi`, `disk`) and the volume's ID within it; the
    /// volume in a few words; and what the backend calls the volume and the
    /// place it is on ("disk partition", "disk"). Programs before backends
    /// (up to 0.4) say none of these: theirs is a NAS volume.
    pub backend: Option<String>,
    pub volume: Option<String>,
    pub volume_about: Option<String>,
    pub noun: Option<String>,
    pub place: Option<String>,
    pub cache_size: Option<u64>,
    pub cache_filled: Option<u64>,
    /// The write log: its size, what it holds, and what the NAS still
    /// lacks.
    pub log_size: Option<u64>,
    pub log_used: Option<u64>,
    pub log_unsent: Option<u64>,
    /// Bytes per second written back to the NAS over the last 10 s.
    pub writeback_rate: Option<u64>,
    /// Bytes read over the last minute, and those that came from the SSD.
    pub reads: Option<u64>,
    pub reads_from_ssd: Option<u64>,
    pub detach_left: Option<u64>,
    pub last_problem: Option<String>,
    pub stop_refused: Option<String>,
    pub stop_refused_unix_ms: Option<u64>,
    pub error: Option<String>,
    pub updated_unix: Option<u64>,
    /// The prefetch job running, or the last one to finish.
    pub prefetch: Option<Prefetch>,
}

/// A prefetch job, from the status file's `prefetch_*` lines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prefetch {
    pub job: u64,
    /// queued, running, waiting-for-nas, done, cancelled or failed.
    pub state: String,
    /// What it loads: a game's name, a folder's.
    pub label: String,
    pub total: u64,
    pub fetched: u64,
    /// Found on the SSD already.
    pub skipped: u64,
    /// Could not be fetched.
    pub missed: u64,
    /// Bytes per second.
    pub rate: u64,
    /// Jobs waiting behind it.
    pub queued: u64,
    /// The status file's own line for people.
    pub text: String,
}

impl Prefetch {
    /// Bytes done: fetched, found on the SSD, or given up.
    pub fn done(&self) -> u64 {
        self.fetched + self.skipped + self.missed
    }

    /// Still under way (or waiting its turn).
    pub fn active(&self) -> bool {
        matches!(self.state.as_str(), "queued" | "running" | "waiting-for-nas")
    }
}

impl Status {
    /// From the status file's keys and values.
    pub fn from_map(m: &BTreeMap<String, String>) -> Status {
        let text = |k: &str| m.get(k).cloned();
        let num = |k: &str| m.get(k).and_then(|v| v.parse().ok());
        Status {
            state: text("state").unwrap_or_default(),
            nas: text("nas"),
            drive: text("drive"),
            cache_path: text("cache_path"),
            backend: text("backend"),
            volume: text("volume"),
            volume_about: text("volume_about"),
            noun: text("noun"),
            place: text("place"),
            cache_size: num("cache_size_bytes"),
            cache_filled: num("cache_filled_bytes"),
            log_size: num("log_size_bytes"),
            log_used: num("log_used_bytes"),
            log_unsent: num("log_unsent_bytes"),
            writeback_rate: num("writeback_per_second_bytes"),
            reads: num("reads_last_minute_bytes"),
            reads_from_ssd: num("reads_from_ssd_last_minute_bytes"),
            detach_left: num("detach_left_bytes"),
            last_problem: text("last_problem"),
            stop_refused: text("stop_refused"),
            stop_refused_unix_ms: num("stop_refused_unix_ms"),
            error: text("error"),
            updated_unix: num("updated_unix"),
            prefetch: num("prefetch_job").map(|job| Prefetch {
                job,
                state: text("prefetch_state").unwrap_or_default(),
                label: text("prefetch_label").unwrap_or_default(),
                total: num("prefetch_total_bytes").unwrap_or(0),
                fetched: num("prefetch_fetched_bytes").unwrap_or(0),
                skipped: num("prefetch_skipped_bytes").unwrap_or(0),
                missed: num("prefetch_missed_bytes").unwrap_or(0),
                rate: num("prefetch_rate_bytes").unwrap_or(0),
                queued: num("prefetch_queued").unwrap_or(0),
                text: text("prefetch").unwrap_or_default(),
            }),
        }
    }

    /// From a status file's text: `key = value` lines.
    pub fn parse(text: &str) -> Status {
        let m = text
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(|l| l.split_once(" = "))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        Status::from_map(&m)
    }

    /// Seconds since the file was written, at `now` (Unix seconds).
    pub fn age(&self, now: u64) -> Option<u64> {
        self.updated_unix.map(|t| now.saturating_sub(t))
    }
}

/// The status object in `drives --json`: numbers and text, taken as text.
fn status_map<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Status>, D::Error> {
    let raw: Option<BTreeMap<String, serde_json::Value>> = Option::deserialize(d)?;
    Ok(raw.map(|m| {
        let text = m
            .into_iter()
            .map(|(k, v)| {
                let v = match v {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                };
                (k, v)
            })
            .collect();
        Status::from_map(&text)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_cachedisk_drives_prints() {
        let json = r#"{
  "drives": [
    {
      "name": "games",
      "service": "cachedisk-games",
      "service_state": "running",
      "pid": 4242,
      "start_at_boot": true,
      "config": "C:\\ProgramData\\cachedisk\\games.conf",
      "config_error": "cannot read C:\\ProgramData\\cachedisk\\games.conf: Access is denied. (os error 5)",
      "settings": null,
      "status_path": "C:\\ProgramData\\cachedisk\\games.status",
      "status": {
        "cache_filled_bytes": 1099511627776,
        "cache_path": "C:\\ProgramData\\cachedisk\\games-cache.bin",
        "cache_size_bytes": 1099511627776,
        "drive": "logged in, disk 5",
        "log_unsent_bytes": 1288490188,
        "nas": "up",
        "pid": 4242,
        "reads_from_ssd_last_minute_bytes": 960,
        "reads_last_minute_bytes": 1000,
        "state": "serving",
        "updated_unix": 1797000000,
        "writeback_per_second_bytes": 325058560
      },
      "status_error": null,
      "status_age_seconds": 0,
      "volumes": [
        {
          "at": "G:\\",
          "label": "Games",
          "file_system": "NTFS",
          "size_bytes": 8796093022208,
          "free_bytes": 7586866544640
        }
      ]
    }
  ]
}"#;
        let list: DriveList = serde_json::from_str(json).unwrap();
        let d = &list.drives[0];
        assert_eq!(d.service_state, "running");
        assert_eq!(d.start_at_boot, Some(true));
        let st = d.status.as_ref().unwrap();
        assert_eq!(st.state, "serving");
        assert_eq!(st.nas.as_deref(), Some("up"));
        assert_eq!(st.cache_size, Some(1 << 40));
        assert_eq!(st.reads_from_ssd, Some(960));
        assert_eq!(st.writeback_rate, Some(325_058_560));
        assert_eq!(d.volumes[0].label.as_deref(), Some("Games"));
        assert_eq!(d.volumes[0].at, "G:\\");
    }

    #[test]
    fn missing_fields_take_defaults() {
        let list: DriveList =
            serde_json::from_str(r#"{"drives":[{"name":"x","status":null,"future_field":[1,2]}]}"#).unwrap();
        assert_eq!(list.drives[0].name, "x");
        assert!(list.drives[0].status.is_none());
        assert!(list.drives[0].volumes.is_empty());
        assert!(list.nasdisk_drives.is_empty());
    }

    #[test]
    fn lists_the_drives_nasdisk_set_up() {
        let list: DriveList = serde_json::from_str(r#"{"drives": [], "nasdisk_drives": ["games", "media"]}"#).unwrap();
        assert_eq!(list.nasdisk_drives, ["games", "media"]);
    }

    #[test]
    fn reads_a_status_file() {
        let st = Status::parse(
            "# cachedisk status\nname = games\nstate = waiting for the NAS volume\nupdated_unix = 100\n\
             log_unsent_bytes = 5\nstop_refused = 2026-12-12 10:00:00 UTC: explorer.exe has the drive open\n",
        );
        assert_eq!(st.state, "waiting for the NAS volume");
        assert_eq!(st.log_unsent, Some(5));
        assert_eq!(st.age(103), Some(3));
        assert!(st.stop_refused.unwrap().ends_with("has the drive open"));
    }

    #[test]
    fn reads_what_cachedisk_local_disks_prints() {
        let json = r#"{"disks":[{"root":"C:\\","label":"Windows","file_system":"NTFS","size_bytes":2000,
            "free_bytes":1000,"device":"PhysicalDrive0","model":"Samsung SSD 990 PRO 2TB","bus":"NVMe",
            "kind":"ssd","unsuitable":null}]}"#;
        let l: LocalDiskList = serde_json::from_str(json).unwrap();
        assert_eq!(l.disks[0].kind, "ssd");
        assert_eq!(l.disks[0].unsuitable, None);
    }
}

/// A line of `cachedisk games --json`: a game with its size (all of them
/// first), then how much of a game is on the SSD, notes, and the end.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum GameLine {
    Game(Game),
    Share(GameShare),
    Note(GameNote),
    Done {
        #[serde(default)]
        games: u64,
    },
    /// A line of a newer cachedisk.
    #[serde(other)]
    Other,
}

/// A Steam game on a drive.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Game {
    pub drive: String,
    /// The Steam library: the folder holding steamapps.
    pub library: String,
    pub appid: u64,
    pub name: String,
    pub installdir: String,
    /// What Steam says it takes.
    pub size: u64,
    pub last_played: Option<u64>,
    /// Steam has it installed (else an update is due or under way).
    pub installed: bool,
    pub folders: Vec<String>,
}

/// How much of a game is on the SSD.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct GameShare {
    pub library: String,
    pub appid: u64,
    pub files: u64,
    /// Its files' sizes, with its workshop items and shader cache.
    pub bytes: u64,
    /// Its blocks on the disk, and those on the SSD.
    pub on_disk: u64,
    pub on_ssd: u64,
    /// Files whose blocks cannot be found: read through the file system.
    pub read_files: u64,
}

/// Something cachedisk games could not do (count a library's games, read a
/// manifest).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct GameNote {
    pub library: Option<String>,
    pub appid: Option<u64>,
    pub text: String,
}

/// `cachedisk backends --json`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct BackendList {
    pub backends: Vec<BackendKind>,
}

/// A kind of place a drive's volume can be: a NAS, a disk, an NBD server.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct BackendKind {
    /// `iscsi`, `disk`.
    pub name: String,
    /// What its card says: "Disk partition".
    pub title: String,
    /// One sentence on what it is for.
    pub about: String,
    /// How setup sets a drive up on it; none: only by hand (the file
    /// backend).
    pub setup: Option<BackendSetup>,
}

/// What setup asks before it can look for volumes.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct BackendSetup {
    pub questions: Vec<Question>,
}

/// A question the Source step asks for a backend.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Question {
    /// Its key in a setup request: `nas_portal`.
    pub key: String,
    /// Its option for `cachedisk volumes`: `nas-portal`.
    pub option: String,
    /// What the field is labelled: "NAS address".
    pub title: String,
    /// One line of help.
    pub about: String,
    /// `text` or `secret`; any other kind is taken as text.
    pub answer: String,
    /// Whether the volumes cannot be found without it.
    pub needed: bool,
    /// Asked only with an answer to this question (a secret goes with its
    /// user name).
    pub with: Option<String>,
}

impl Question {
    /// A secret: never on a command line, and hidden as it is typed.
    pub fn secret(&self) -> bool {
        self.answer == "secret"
    }
}

/// `cachedisk volumes KIND --json`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct VolumeList {
    pub backend: String,
    /// Facts about the search (the address asked, the name this computer
    /// logs in as), in the order the program gives them.
    #[serde(deserialize_with = "pairs")]
    pub about: Vec<(String, String)>,
    pub volumes: Vec<Candidate>,
}

/// One thing a drive can be set up on.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Candidate {
    /// The keys and values a setup request picks it by, with the answers.
    #[serde(deserialize_with = "pairs")]
    pub pick: Vec<(String, String)>,
    pub title: String,
    pub detail: String,
    /// What setup's command line names it by, after the drive (the
    /// password prompt shows it).
    pub named: String,
    pub size_bytes: Option<u64>,
    pub sector: Option<u32>,
    pub contents: Option<FoundContents>,
    /// Why what it holds cannot be told.
    pub contents_error: Option<String>,
    /// What setting a drive up on it erases, in words.
    pub erases: Option<String>,
    /// Reasons to think twice.
    pub warnings: Vec<String>,
    /// Why it cannot be picked.
    pub blocked: Option<String>,
    /// The drive here that uses it.
    pub in_use_by: Option<String>,
    /// A name to suggest for a drive on it.
    pub name: Option<String>,
}

impl Candidate {
    /// Whether a drive can be set up on it.
    pub fn usable(&self) -> bool {
        self.blocked.is_none() && self.in_use_by.is_none()
    }

    /// A $disk volume already, which a new drive keeps.
    pub fn is_cachedisk(&self) -> bool {
        self.contents.as_ref().is_some_and(|c| c.kind == "cachedisk")
    }

    /// Nothing on it yet, and nothing to erase.
    pub fn is_blank(&self) -> bool {
        self.contents.as_ref().is_some_and(|c| c.kind == "blank") && self.erases.is_none()
    }
}

/// A JSON object of text values, in its own order.
fn pairs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<(String, String)>, D::Error> {
    struct Pairs;
    impl<'de> serde::de::Visitor<'de> for Pairs {
        type Value = Vec<(String, String)>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object of text values")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut m: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(kv) = m.next_entry::<String, String>()? {
                out.push(kv);
            }
            Ok(out)
        }
    }
    d.deserialize_map(Pairs)
}

/// What a volume holds.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FoundContents {
    /// blank, cachedisk or other.
    pub kind: String,
    /// A cachedisk volume's label.
    pub label: String,
    /// What other data looks like: "an NTFS file system".
    pub what: String,
}

#[cfg(test)]
mod game_tests {
    use super::*;

    #[test]
    fn reads_what_cachedisk_games_prints() {
        let lines = [
            r#"{"event":"game","drive":"games","library":"G:\\SteamLibrary","appid":1938090,"name":"Call of Duty®","installdir":"Call of Duty HQ","size":166106710016,"last_played":1797000000,"installed":true,"state_flags":4,"folders":["G:\\SteamLibrary\\steamapps\\common\\Call of Duty HQ"]}"#,
            r#"{"event":"note","drive":"games","library":"G:\\SteamLibrary","text":"access denied"}"#,
            r#"{"event":"share","library":"G:\\SteamLibrary","appid":1938090,"files":7525,"folders":300,"bytes":166000000000,"on_disk":166100000000,"on_ssd":83050000000,"read_files":11,"read_bytes":2352,"errors":0}"#,
            r#"{"event":"done","games":1}"#,
            r#"{"event":"later","x":1}"#,
        ];
        let got: Vec<GameLine> = lines.iter().map(|l| serde_json::from_str(l).unwrap()).collect();
        let GameLine::Game(g) = &got[0] else { panic!("{:?}", got[0]) };
        assert_eq!(
            (g.appid, g.name.as_str(), g.last_played, g.installed),
            (1_938_090, "Call of Duty®", Some(1_797_000_000), true)
        );
        assert_eq!(g.folders, [r"G:\SteamLibrary\steamapps\common\Call of Duty HQ"]);
        assert_eq!(
            got[1],
            GameLine::Note(GameNote {
                library: Some(r"G:\SteamLibrary".into()),
                appid: None,
                text: "access denied".into()
            })
        );
        let GameLine::Share(s) = &got[2] else { panic!() };
        assert_eq!((s.on_disk, s.on_ssd, s.read_files), (166_100_000_000, 83_050_000_000, 11));
        assert_eq!(got[3], GameLine::Done { games: 1 });
        assert_eq!(got[4], GameLine::Other);
    }

    #[test]
    fn reads_the_prefetch_job_of_a_status_file() {
        let st = Status::parse(
            "state = serving\nprefetch = running: Call of Duty®, 12 GiB of 155 GiB (8%)\nprefetch_job = 3\n\
             prefetch_state = running\nprefetch_label = Call of Duty®\nprefetch_total_bytes = 1000\n\
             prefetch_fetched_bytes = 300\nprefetch_skipped_bytes = 100\nprefetch_missed_bytes = 0\n\
             prefetch_rate_bytes = 50\nprefetch_queued = 1\n",
        );
        let p = st.prefetch.unwrap();
        assert_eq!(
            (p.job, p.state.as_str(), p.label.as_str(), p.done(), p.total, p.queued),
            (3, "running", "Call of Duty®", 400, 1000, 1)
        );
        assert!(p.active());
        assert!(p.text.starts_with("running: Call of Duty®"));
        assert!(Status::parse("prefetch = none\n").prefetch.is_none());
    }
}
