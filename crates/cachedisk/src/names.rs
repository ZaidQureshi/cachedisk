//! The names a drive gives itself where other systems keep them: its
//! iSCSI names, its disk's vendor, product and serial number, and on Linux
//! its NBD device's backend name. `names` in the configuration picks them:
//!
//! - `names = cachedisk`, which `cachedisk setup` writes for every new drive;
//! - `names = nasdisk`, the names of cachedisk before it was renamed, and
//!   the default when the setting is absent: a drive set up then keeps the
//!   disk Windows, the NAS and its file systems know, with the program
//!   renamed under it.
//!
//! Only the defaults follow `names`: `iqn`, `name`, `chap_user` and
//! `nas_initiator_name` set in the configuration stay as they are.

use std::fmt;

/// The names a drive gives itself where other systems keep them. Drives set up before the program was
/// renamed say nothing in their settings, and must keep the identity Windows and the NAS know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Names {
    Cachedisk,
    #[default]
    Nasdisk,
}

impl Names {
    pub fn parse(v: &str) -> Result<Names, String> {
        Names::of_word(&v.to_ascii_lowercase())
            .ok_or_else(|| "names must be cachedisk (new drives) or nasdisk (drives set up before the rename)".into())
    }

    fn of_word(word: &str) -> Option<Names> {
        [Names::Cachedisk, Names::Nasdisk].into_iter().find(|n| n.word() == word)
    }

    pub fn word(self) -> &'static str {
        match self {
            Names::Cachedisk => "cachedisk",
            Names::Nasdisk => "nasdisk",
        }
    }

    /// The drive's iSCSI target name, unless `iqn` sets one (Windows logs in to it, and saves it with the
    /// login).
    pub fn target_iqn(self, drive: &str) -> String {
        format!("iqn.2026-12.local.{self}:{drive}")
    }

    pub fn initiator_iqn(self, host: &str) -> String {
        format!("iqn.2026-12.local.{self}.client:{host}")
    }

    /// At most 8 characters, as SCSI takes them; the product at most 16.
    pub fn vendor(self) -> &'static str {
        match self {
            Names::Cachedisk => "CACHEDSK",
            Names::Nasdisk => "NASDISK",
        }
    }

    pub fn product(self) -> &'static str {
        self.word()
    }

    /// The served disk's serial number, from its volume's UUID with or without dashes.
    pub fn serial(self, volume: &str) -> Option<String> {
        let hex = volume.replace('-', "");
        (hex.len() >= 16 && hex.bytes().all(|c| c.is_ascii_hexdigit()))
            .then(|| format!("{self}{}", &hex[..16]).to_ascii_uppercase())
    }

    /// The backend name of the drive's NBD device: a serve that starts again finds the device by it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn backend_id(self, drive: &str, volume: &str) -> String {
        format!("{self}:{drive}:{volume}")
    }

    /// The names and the volume in a backend name, if a drive made it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn of_backend(backend: &str) -> Option<(Names, &str)> {
        let (word, rest) = backend.trim().split_once(':')?;
        Some((Names::of_word(word)?, rest.rsplit_once(':')?.1))
    }
}

impl fmt::Display for Names {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.word())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_means_the_names_drives_had_before() {
        assert_eq!(Names::default(), Names::Nasdisk);
        assert_eq!(Names::parse("CacheDisk"), Ok(Names::Cachedisk));
        assert_eq!(Names::parse("nasdisk"), Ok(Names::Nasdisk));
        assert!(Names::parse("$disk").is_err());
    }

    #[test]
    fn old_drives_keep_every_name_they_had() {
        let n = Names::Nasdisk;
        assert_eq!(n.target_iqn("games"), "iqn.2026-12.local.nasdisk:games");
        assert_eq!(n.initiator_iqn("beast"), "iqn.2026-12.local.nasdisk.client:beast");
        assert_eq!((n.vendor(), n.product()), ("NASDISK", "nasdisk"));
        let volume = "0123abcd-ef01-2345-6789-abcdef012345";
        assert_eq!(n.serial(volume).as_deref(), Some("NASDISK0123ABCDEF012345"));
        assert_eq!(n.backend_id("games", volume), format!("nasdisk:games:{volume}"));
    }

    #[test]
    fn new_drives_have_cachedisk_names() {
        let n = Names::Cachedisk;
        assert_eq!(n.target_iqn("games"), "iqn.2026-12.local.cachedisk:games");
        assert_eq!(n.initiator_iqn("beast"), "iqn.2026-12.local.cachedisk.client:beast");
        assert!(n.vendor().len() <= 8 && n.product().len() <= 16);
        assert_eq!(n.serial("0123abcdef0123456789abcdef012345").as_deref(), Some("CACHEDISK0123ABCDEF012345"));
        assert_eq!(n.serial("0123"), None);
        assert_eq!(n.serial("0123abcdef01234x"), None);
    }

    #[test]
    fn backend_names_give_names_and_volume() {
        for n in [Names::Cachedisk, Names::Nasdisk] {
            let b = n.backend_id("my-games:2", "0123");
            assert_eq!(Names::of_backend(&format!("{b}\n")), Some((n, "0123")));
        }
        assert_eq!(Names::of_backend("some-other-server"), None);
        assert_eq!(Names::of_backend("other:x:0123"), None);
    }

    /// Windows tells a drive's disk from others by its vendor.
    #[cfg(windows)]
    #[test]
    fn both_vendors_are_drives() {
        use cachedisk_engine::win::is_loopback_vendor;
        for n in [Names::Cachedisk, Names::Nasdisk] {
            assert!(is_loopback_vendor(n.vendor()) && is_loopback_vendor(&format!("{:8}", n.vendor())), "{n}");
        }
        assert!(!is_loopback_vendor("TrueNAS"));
    }
}
