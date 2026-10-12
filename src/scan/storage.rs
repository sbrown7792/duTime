//! Is the storage under a root the storage that is supposed to be there?
//!
//! duTime records what it *sees*, and absence is recorded as deletion: a path
//! the previous scan found and this one did not is marked gone. That is right
//! when the files were deleted, and badly wrong when the walk simply could not
//! see them. Measured, on a tmpfs standing in for a NAS:
//!
//! ```text
//! scan 1   mounted        18.0 MiB
//! scan 2   NOT mounted       0 B    <- every file recorded as deleted
//! scan 3   mounted again  18.0 MiB  <- every file recorded as new
//! ```
//!
//! A mount that arrives a minute after the service starts — a NAS at boot — is
//! enough. Scan 2 is a cliff in every chart, and scan 3 is worse than it
//! looks: the files come back as *new* paths, so each one's history before the
//! reboot is cut off from its history after.
//!
//! A root whose directory cannot be read does the same thing, so the checks
//! here all answer one question before anything is recorded: is what the walk
//! is about to see, or just saw, the tree this root's history is a history
//! of? When the answer is no, the scan is refused with [`StorageUnavailable`]
//! and nothing is written. Missing an hour of samples costs nothing; recording
//! a deletion that never happened corrupts every window that spans it.
//!
//! Three signals, because each misses something the others catch:
//!
//! * **`/etc/fstab`** says a filesystem belongs at or above the root, deeper
//!   than whatever is actually mounted there now. Needs no history, so it
//!   protects even the very first scan of a root.
//! * **History**: the root's mount point has moved *up* since the last scan
//!   that was recorded — it was its own mount, or under one, and now it is
//!   just a directory on the filesystem beneath. Catches mounts that fstab
//!   does not know about: systemd `.mount` units, autofs maps, manual mounts.
//! * **autofs**: the root's mount is an automount placeholder, meaning the
//!   trigger did not mount anything.

use super::mounts::{MountTable, unescape};
use std::path::{Path, PathBuf};

/// The filesystem a root was found on, at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootMount {
    pub mount_point: PathBuf,
    pub fstype: String,
    pub source: String,
    /// Unique per mount *instance*. Compared only within a single walk, to
    /// notice the filesystem changing underneath it. Never across scans: a
    /// healthy NAS gets a new id every time it is mounted, so comparing ids
    /// across a reboot would refuse every scan after one.
    pub mount_id: i64,
}

impl RootMount {
    pub fn of(table: &MountTable, root: &Path) -> Option<Self> {
        table.find_mount_for(root).map(|e| Self {
            mount_point: e.mount_point.clone(),
            fstype: e.fstype.clone(),
            source: e.source.clone(),
            mount_id: e.mount_id,
        })
    }

    /// `cifs //nas/media at /media/NASmedia`, for messages.
    pub fn describe(&self) -> String {
        describe(&self.fstype, &self.source, &self.mount_point)
    }
}

fn describe(fstype: &str, source: &str, mount_point: &Path) -> String {
    // Virtual filesystems name themselves as their source: "tmpfs tmpfs".
    if source.is_empty() || source == "none" || source == fstype {
        format!("{fstype} at {}", mount_point.display())
    } else {
        format!("{fstype} {source} at {}", mount_point.display())
    }
}

/// Nothing coherent could be observed, so nothing was recorded.
///
/// A distinct type rather than a string so the scheduler can tell it apart
/// from a scan that failed: this one is expected to clear up on its own — the
/// NAS finishes booting, the mount arrives — so it is retried within a minute
/// rather than an interval later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageUnavailable(pub String);

impl std::fmt::Display for StorageUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StorageUnavailable {}

/// Does this error mean the root's storage was missing, rather than a fault?
pub fn is_storage_unavailable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<StorageUnavailable>())
}

const CONSEQUENCE: &str = "Scanning it now would record everything normally there as deleted, \
                           so nothing was recorded.";

/// The checks that need no history: automount placeholders, and what
/// `/etc/fstab` says should be mounted on the way to this root.
pub fn check_now(root: &Path, now: &RootMount, fstab: &[PathBuf]) -> Result<(), StorageUnavailable> {
    if now.fstype == "autofs" {
        return Err(StorageUnavailable(format!(
            "{} is on an automount at {} that did not mount anything. {CONSEQUENCE}",
            root.display(),
            now.mount_point.display()
        )));
    }
    // An fstab mount point on the path to the root, strictly deeper than the
    // mount the root is actually on, is a filesystem that should be there and
    // is not. Shallower ones — `/`, say — are simply further up the chain.
    if let Some(expected) = fstab
        .iter()
        .filter(|e| root.starts_with(e) && e.starts_with(&now.mount_point) && **e != now.mount_point)
        .max_by_key(|e| e.components().count())
    {
        return Err(StorageUnavailable(format!(
            "{} is not mounted: /etc/fstab mounts a filesystem at {}, but the root is on {} \
             instead. {CONSEQUENCE}",
            root.display(),
            expected.display(),
            now.describe()
        )));
    }
    Ok(())
}

/// What changed between the storage of the last recorded scan and now.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Same,
    /// A real change, but one where recording what is there now is right —
    /// something was mounted over the root, or the same mount point now
    /// carries a different filesystem. Worth a log line, not a refusal.
    Accepted(String),
    Missing(StorageUnavailable),
}

/// Compare the storage the root is on now with the storage it was on at the
/// last scan that was recorded.
///
/// The root's mount point can only ever be the root itself or one of its
/// ancestors, so the two always lie on one chain and the question is which way
/// it moved. **Up** means a mount that used to hold the root is no longer
/// there and the walk would see the bare directory beneath it: refuse. **Down**
/// means something was mounted over the root since: its contents genuinely
/// changed, so record them.
pub fn compare(
    root: &Path,
    now: &RootMount,
    prev_mount_point: &Path,
    prev_fstype: &str,
    prev_source: &str,
) -> Change {
    let prev = describe(prev_fstype, prev_source, prev_mount_point);
    if now.mount_point == prev_mount_point {
        if now.fstype == prev_fstype {
            return Change::Same;
        }
        // Not refused. The commonest reason is deliberate — a share moved
        // from cifs to nfs — and the dangerous case, an automount placeholder
        // showing through, is already refused by `check_now`.
        return Change::Accepted(format!(
            "{} was on {prev} and is on {} now",
            root.display(),
            now.describe()
        ));
    }
    if prev_mount_point.starts_with(&now.mount_point) {
        return Change::Missing(StorageUnavailable(format!(
            "{} is not on the filesystem it was last scanned on: it was on {prev}, and is on {} \
             now, so whatever is normally mounted there is missing. {CONSEQUENCE} If the change \
             is permanent, set `accept_mount_change = true` on this root for one scan, or pass \
             --accept-mount-change to `dutime scan`.",
            root.display(),
            now.describe()
        )));
    }
    Change::Accepted(format!(
        "a filesystem is now mounted over {}: it was on {prev} and is on {} now",
        root.display(),
        now.describe()
    ))
}

/// Mount points named in an fstab, in the order given.
///
/// Swap and `none` entries are dropped: they name no place in the tree. Mount
/// points are octal-escaped exactly as in mountinfo (`\040` for a space).
pub fn parse_fstab(raw: &str) -> Vec<PathBuf> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (_spec, file, vfstype) = (f.next()?, f.next()?, f.next()?);
            if vfstype == "swap" || !file.starts_with('/') {
                return None;
            }
            let p = PathBuf::from(unescape(file));
            // Resolve the way the root was resolved, so a mount point reached
            // through a symlink still compares equal. A mount point that does
            // not exist keeps its literal form.
            Some(p.canonicalize().unwrap_or(p))
        })
        .collect()
}

/// The fstab on this machine, or nothing if it cannot be read — which only
/// costs the one check that needs it.
pub fn system_fstab() -> Vec<PathBuf> {
    std::fs::read_to_string("/etc/fstab").map(|s| parse_fstab(&s)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(mp: &str, fstype: &str, source: &str) -> RootMount {
        RootMount {
            mount_point: mp.into(),
            fstype: fstype.into(),
            source: source.into(),
            mount_id: 1,
        }
    }

    const NAS: &str = "/media/NASmedia";

    /// The incident this module exists for: at boot, before the NAS arrives,
    /// `/media/NASmedia` is an empty directory on `/`.
    #[test]
    fn a_mount_that_has_gone_away_is_refused() {
        let now = at("/", "ext4", "/dev/nvme0n1p2");
        match compare(Path::new(NAS), &now, Path::new(NAS), "cifs", "//nas/media") {
            Change::Missing(e) => {
                assert!(e.0.contains("cifs //nas/media at /media/NASmedia"), "{}", e.0);
                assert!(e.0.contains("ext4 /dev/nvme0n1p2 at /"), "{}", e.0);
                assert!(e.0.contains("accept_mount_change"), "no way out offered: {}", e.0);
            }
            other => panic!("a missing mount was not refused: {other:?}"),
        }
    }

    /// The same, one level down: the root is a directory *on* the NAS.
    #[test]
    fn a_root_inside_a_missing_mount_is_refused() {
        let now = at("/", "ext4", "/dev/sda1");
        let c = compare(Path::new("/media/NASmedia/Movies"), &now, Path::new(NAS), "nfs4", "nas:/v1");
        assert!(matches!(c, Change::Missing(_)), "{c:?}");
    }

    #[test]
    fn a_healthy_remount_is_the_same_storage() {
        // A reboot gives the NAS a new mount id and possibly a new source
        // spelling; neither is a reason to refuse.
        let now = at(NAS, "cifs", "//192.168.1.5/media");
        assert_eq!(compare(Path::new(NAS), &now, Path::new(NAS), "cifs", "//nas/media"), Change::Same);
    }

    /// Something mounted *over* the root since: its contents really did
    /// change, and recording them is right.
    #[test]
    fn a_new_mount_over_the_root_is_recorded_not_refused() {
        let now = at(NAS, "cifs", "//nas/media");
        let c = compare(Path::new(NAS), &now, Path::new("/"), "ext4", "/dev/sda1");
        assert!(matches!(c, Change::Accepted(_)), "{c:?}");
    }

    #[test]
    fn a_new_filesystem_at_the_same_mount_point_is_noted_not_refused() {
        let now = at(NAS, "nfs4", "nas:/media");
        let c = compare(Path::new(NAS), &now, Path::new(NAS), "cifs", "//nas/media");
        assert!(matches!(c, Change::Accepted(_)), "{c:?}");
    }

    /// No history needed: fstab alone says the NAS should be there.
    #[test]
    fn fstab_catches_a_missing_mount_on_the_very_first_scan() {
        let fstab = parse_fstab(
            "# /etc/fstab\n\
             UUID=abcd  /  ext4  defaults  0 1\n\
             //nas/media  /media/NASmedia  cifs  credentials=/root/.smb,nofail  0 0\n",
        );
        let now = at("/", "ext4", "/dev/nvme0n1p2");
        let e = check_now(Path::new(NAS), &now, &fstab).unwrap_err();
        assert!(e.0.contains("/etc/fstab mounts a filesystem at /media/NASmedia"), "{}", e.0);

        // Mounted: fine.
        let now = at(NAS, "cifs", "//nas/media");
        assert_eq!(check_now(Path::new(NAS), &now, &fstab), Ok(()));
        // A root that has nothing to do with the NAS: fine.
        let now = at("/", "ext4", "/dev/nvme0n1p2");
        assert_eq!(check_now(Path::new("/home/steven"), &now, &fstab), Ok(()));
    }

    /// A mount *below* the root is the walker's business — it declines to
    /// cross it and says so — not a reason to refuse the whole root.
    #[test]
    fn fstab_mounts_below_the_root_are_not_this_check_s_concern() {
        let fstab = parse_fstab("//nas/media /media/NASmedia cifs defaults 0 0\n");
        let now = at("/", "ext4", "/dev/nvme0n1p2");
        assert_eq!(check_now(Path::new("/media"), &now, &fstab), Ok(()));
    }

    #[test]
    fn an_automount_that_did_not_mount_is_refused() {
        let now = at(NAS, "autofs", "systemd-1");
        let e = check_now(Path::new(NAS), &now, &[]).unwrap_err();
        assert!(e.0.contains("automount"), "{}", e.0);
    }

    #[test]
    fn fstab_parsing_skips_what_names_no_place() {
        let got = parse_fstab(
            "  # comment\n\n\
             /dev/sda2 none swap sw 0 0\n\
             /swapfile swap swap defaults 0 0\n\
             tmpfs /tmp tmpfs defaults 0 0\n\
             //nas/My\\040Media /mnt/My\\040Media cifs defaults 0 0\n\
             truncated-line /only\n",
        );
        assert_eq!(got, vec![PathBuf::from("/tmp"), PathBuf::from("/mnt/My Media")]);
    }

    #[test]
    fn the_error_is_recognisable_through_context() {
        let e = anyhow::Error::new(StorageUnavailable("x".into())).context("scanning /media/NASmedia");
        assert!(is_storage_unavailable(&e));
        assert!(!is_storage_unavailable(&anyhow::anyhow!("something else")));
    }
}
