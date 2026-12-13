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

/// Which names the drive uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Names {
    /// cachedisk's names, for drives set up by cachedisk 0.3 and later.
    Cachedisk,
    /// The names drives set up before the rename have.
    #[default]
    Nasdisk,
}

impl Names {
    pub fn parse(v: &str) -> Result<Names, String> {
        match v.to_ascii_lowercase().as_str() {
            "cachedisk" => Ok(Names::Cachedisk),
            "nasdisk" => Ok(Names::Nasdisk),
            _ => Err("names must be cachedisk (new drives) or nasdisk (drives set up before the rename)".into()),
        }
    }

    /// The word every name is made from.
    pub fn word(self) -> &'static str {
        match self {
            Names::Cachedisk => "cachedisk",
            Names::Nasdisk => "nasdisk",
        }
    }

    /// The drive's iSCSI target name, unless `iqn` sets one (Windows logs
    /// in to it, and saves it with the login).
    pub fn target_iqn(self, drive: &str) -> String {
        format!("iqn.2026-12.local.{}:{drive}", self.word())
    }

    /// The name cachedisk logs in to the NAS with, unless
    /// `nas_initiator_name` sets one (the NAS may allow only this name).
    pub fn initiator_iqn(self, host: &str) -> String {
        format!("iqn.2026-12.local.{}.client:{host}", self.word())
    }

    /// The served disk's vendor (8 characters at most) and product (16).
    pub fn vendor(self) -> &'static str {
        match self {
            Names::Cachedisk => "CACHEDSK",
            Names::Nasdisk => "NASDISK",
        }
    }

    pub fn product(self) -> &'static str {
        self.word()
    }

    /// The served disk's serial number, from its volume's UUID (as text,
    /// with or without dashes): what Windows shows as the disk's serial,
    /// and what prefetch matches a path's disk with.
    pub fn serial(self, volume: &str) -> Option<String> {
        let hex: String = volume.chars().filter(|c| *c != '-').collect();
        let prefix = match self {
            Names::Cachedisk => "CACHEDISK",
            Names::Nasdisk => "NASDISK",
        };
        (hex.len() >= 16 && hex.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| format!("{prefix}{}", hex[..16].to_ascii_uppercase()))
    }

    /// What an NBD device's backend file says for the drive `drive` on
    /// `volume`: how a serve that starts again finds the device the last one
    /// left, and how udev names it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn backend_id(self, drive: &str, volume: &str) -> String {
        format!("{}:{drive}:{volume}", self.word())
    }

    /// The names and volume of a backend name, if a drive made it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn of_backend(backend: &str) -> Option<(Names, &str)> {
        let (word, rest) = backend.trim().split_once(':')?;
        let names = [Names::Cachedisk, Names::Nasdisk].into_iter().find(|n| n.word() == word)?;
        let (_, volume) = rest.rsplit_once(':')?;
        Some((names, volume))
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
