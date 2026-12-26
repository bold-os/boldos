//! The install profile (`docs/parts/profiles.md`): which kind of Mac this helperd runs on. `appliance` (the default, the
//! only one shipped) is a dedicated Mac whose rows run as `_boldsvc`. `workstation` is the owner's own Mac: the rows
//! run as the owner, under an owner-mode supervisor (a LaunchAgent in the owner's GUI session), and the dashboard is
//! optional. The profile is a start flag of helperd (`--profile`), written by whoever writes its plist; it is never a
//! verb argument.
//!
//! What the profile changes here: the service user's `HOME` (`svc_home`), the supervisor's root and state
//! (`svc_root`, and from it `staging`, and in `tree.rs` the row logs and the supervisor client's flags), which
//! supervisor trees there are (`Tree::exists`), and which ids a plist needs
//! (`plists.rs` in helperd). The appliance values are the constants they always were.

use crate::Config;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Appliance,
    Workstation,
}

impl Profile {
    pub fn parse(s: &str) -> Option<Profile> {
        match s {
            "appliance" => Some(Profile::Appliance),
            "workstation" => Some(Profile::Workstation),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Profile::Appliance => "appliance",
            Profile::Workstation => "workstation",
        }
    }
}

/// The supervisor's root under the owner's home in the workstation profile: the default state root of a personal
/// tree (`boldos/src/ctx.rs`, `default_state`).
pub const WORKSTATION_ROOT: &str = bold_proto::paths::STATE_UNDER_HOME;

/// A home directory helperd will accept on its command line: absolute, no empty, `.` or `..` part (checked on the
/// text: `Path::components` drops a `.`), no trailing `/`, at most 256 bytes, and only `A-Z a-z 0-9 / . _ - space`
/// (it goes into a plist and a command's environment unquoted).
pub fn valid_home(p: &str) -> bool {
    p.len() <= 256
        && p.len() > 1
        && Path::new(p).is_absolute()
        && p.split('/')
            .skip(1)
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._- ".contains(&b))
}

impl Config {
    /// Switch this config to the workstation profile, after checking the start flags it needs: the owner's uid as
    /// the service uid (the rows run as the owner), a service gid, a socket gid, and the owner's home. The appliance
    /// needs none of this and keeps `Config::under`'s values.
    pub fn set_workstation(&mut self, home: &str) -> Result<(), String> {
        let owner = self
            .owner_uid
            .ok_or("--profile workstation needs --owner-uid")?;
        if self.svc_uid != Some(owner) {
            return Err(
                "--profile workstation runs the rows as the owner: --svc-uid must be the --owner-uid".into(),
            );
        }
        if self.svc_gid.is_none() || self.ctl_gid.is_none() {
            return Err("--profile workstation needs --svc-gid and --ctl-gid".into());
        }
        if !valid_home(home) {
            return Err(format!(
                "--svc-home {home:?}: an absolute path of A-Z a-z 0-9 / . _ - and space, no . or .. part"
            ));
        }
        let home = PathBuf::from(home);
        let root = home.join(WORKSTATION_ROOT);
        self.profile = Profile::Workstation;
        self.staging = root.join("staging");
        self.svc_home = home;
        self.svc_root = root;
        // The supervisor watchdog judges `system/co.boldos.supd`; the owner-mode supervisor is a LaunchAgent in
        // `gui/<owner>`, which it does not know yet (docs/parts/profiles.md, workstation: not built).
        self.sup_judge = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        let mut c = Config::under(Path::new("/r"), Path::new("/r/modules"));
        (c.owner_uid, c.ctl_gid, c.svc_uid, c.svc_gid) =
            (Some(501), Some(302), Some(501), Some(20));
        c
    }

    #[test]
    fn the_appliance_keeps_its_constants() {
        let c = Config::under(Path::new("/"), Path::new(bold_proto::paths::MODULES));
        assert_eq!(c.profile, Profile::Appliance);
        assert_eq!(c.svc_home, Path::new(bold_proto::paths::DATA));
        assert_eq!(c.svc_root, Path::new(bold_proto::paths::DATA));
        assert_eq!(c.staging, Path::new("/var/boldos/staging"));
    }

    #[test]
    fn the_workstation_takes_its_paths_from_the_owners_home() {
        let mut c = cfg();
        c.sup_judge = true;
        c.set_workstation("/Users/someone").unwrap();
        assert_eq!(c.profile, Profile::Workstation);
        let root = Path::new("/Users/someone/Library/Application Support/BoldOS");
        assert_eq!(c.svc_home, Path::new("/Users/someone"));
        assert_eq!(c.svc_root, root);
        assert_eq!(c.staging, root.join("staging"));
        assert!(!c.sup_judge);
    }

    #[test]
    fn the_workstation_refuses_missing_or_mismatched_ids_and_a_bad_home() {
        let mut c = cfg();
        c.svc_uid = Some(303);
        assert!(c
            .set_workstation("/Users/someone")
            .unwrap_err()
            .contains("--svc-uid"));
        let mut c = cfg();
        c.owner_uid = None;
        assert!(c.set_workstation("/Users/someone").is_err());
        let mut c = cfg();
        c.ctl_gid = None;
        assert!(c.set_workstation("/Users/someone").is_err());
        for bad in [
            "",
            "/",
            "Users/x",
            "/Users/../x",
            "/Users/./x",
            "/Users//x",
            "/Users/x/",
            "/Users/x<y",
            "/Users/x\"",
            "/Users/$x",
        ] {
            let mut c = cfg();
            assert!(c.set_workstation(bad).is_err(), "{bad:?}");
            assert_eq!(c.profile, Profile::Appliance, "{bad:?}: left unchanged");
        }
        assert!(valid_home("/Users/some one/x_y-1.z"));
        assert_eq!(Profile::parse("workstation"), Some(Profile::Workstation));
        assert_eq!(Profile::parse("embedded"), None);
    }
}
