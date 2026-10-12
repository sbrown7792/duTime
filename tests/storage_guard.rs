//! A root whose storage is missing must not be recorded as emptied.
//!
//! Before this existed, a NAS that mounted a minute after the service started
//! was scanned as the empty directory underneath it: every file recorded as
//! deleted, then — once the mount arrived — every file recorded as new, under
//! a new identity, cutting each one's history in two. An unreadable root did
//! the same. These tests drive the real walker and the real commit; the mount
//! itself is described rather than performed, since mounting needs privileges
//! a test run does not have. `scan::storage` holds the decision rules and
//! their own tests.

use dutime::scan::storage::{RootMount, is_storage_unavailable};
use dutime::scan::walker::{ScanOptions, ScanResult, scan};
use dutime::store::Store;
use dutime::store::commit::{CommitOptions, commit_scan};
use std::fs;
use std::path::{Path, PathBuf};

struct Fixture {
    store: Store,
    dir: tempfile::TempDir,
    root_id: i64,
    clock: i64,
}

impl Fixture {
    fn new() -> Self {
        fs::create_dir_all("target/fixtures").unwrap();
        let dir = tempfile::Builder::new().prefix("dutime-guard-").tempdir_in("target/fixtures").unwrap();
        let store = Store::open_in_memory().unwrap();
        let root_id = store.ensure_root(&dir.path().canonicalize().unwrap()).unwrap();
        Self { store, dir, root_id, clock: 1_700_000_000 }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn write(&self, rel: &str, bytes: usize) {
        let p = self.root().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![7u8; bytes]).unwrap();
    }

    fn walk(&self) -> anyhow::Result<ScanResult> {
        let mut o = ScanOptions::new(self.root());
        o.threads = 2;
        scan(&o)
    }

    /// Commit a walk as though the root had been found on `mount`.
    fn commit_on(&mut self, mut r: ScanResult, mount: RootMount, accept: bool) -> anyhow::Result<()> {
        r.stats.root_mount = Some(mount);
        let roll = r.tree.rollup();
        self.clock += 300;
        let root = self.root();
        commit_scan(
            &mut self.store,
            self.root_id,
            &root,
            &r.tree,
            &roll,
            &r.stats,
            self.clock,
            10,
            &CommitOptions { accept_mount_change: accept, ..CommitOptions::default() },
        )
        .map(|_| ())
    }

    fn scans(&self) -> i64 {
        self.store.scan_count(self.root_id).unwrap()
    }

    /// Paths the store currently believes were deleted.
    fn dead(&self) -> i64 {
        self.store
            .conn
            .query_row("SELECT COUNT(*) FROM path WHERE died_scan IS NOT NULL", [], |r| r.get(0))
            .unwrap()
    }
}

fn mount(mp: &Path, fstype: &str, source: &str) -> RootMount {
    RootMount {
        mount_point: mp.to_path_buf(),
        fstype: fstype.into(),
        source: source.into(),
        mount_id: 42,
    }
}

/// The incident, end to end through the commit. Scan 1 sees the NAS. Then
/// the NAS is gone and the walk sees the empty directory beneath it, on `/`.
/// That walk must not become a scan; nothing may be marked deleted.
#[test]
fn a_missing_mount_is_refused_and_nothing_is_marked_deleted() {
    let mut f = Fixture::new();
    f.write("Movies/a.mkv", 3 << 20);
    f.write("TV/b.mkv", 2 << 20);
    let nas = mount(&f.root(), "cifs", "//nas/media");
    f.commit_on(f.walk().unwrap(), nas.clone(), false).unwrap();
    assert_eq!(f.scans(), 1);

    // The NAS is not mounted: the directory underneath is empty.
    fs::remove_dir_all(f.root().join("Movies")).unwrap();
    fs::remove_dir_all(f.root().join("TV")).unwrap();
    let underneath = f.walk().unwrap();
    let e = f
        .commit_on(underneath, mount(Path::new("/"), "ext4", "/dev/nvme0n1p2"), false)
        .unwrap_err();

    assert!(is_storage_unavailable(&e), "refused for the wrong reason: {e:#}");
    assert!(format!("{e:#}").contains("cifs //nas/media"), "does not say what is missing: {e:#}");
    assert_eq!(f.scans(), 1, "the walk of the empty directory was recorded as a scan");
    assert_eq!(f.dead(), 0, "files on the missing mount were marked deleted");

    // The NAS comes back: an ordinary scan, and the same files, not new ones.
    f.write("Movies/a.mkv", 3 << 20);
    f.write("TV/b.mkv", 2 << 20);
    f.commit_on(f.walk().unwrap(), nas, false).unwrap();
    assert_eq!(f.scans(), 2);
    assert_eq!(f.dead(), 0, "files came back under new identities");
    let born_later: i64 = f
        .store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM path WHERE born_scan > (SELECT MIN(scan_id) FROM scan)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(born_later, 0, "the history of files on the NAS was cut in two");
}

/// The escape hatch for the one legitimate case — a mount removed for good,
/// its data now in the directory beneath — records the scan, and from then on
/// the new storage is the reference.
#[test]
fn accept_mount_change_records_the_scan_once_and_moves_the_reference() {
    let mut f = Fixture::new();
    f.write("old/a.bin", 2 << 20);
    f.commit_on(f.walk().unwrap(), mount(&f.root(), "cifs", "//nas/media"), false).unwrap();

    let local = mount(Path::new("/"), "ext4", "/dev/sda1");
    f.commit_on(f.walk().unwrap(), local.clone(), true).unwrap();
    assert_eq!(f.scans(), 2);

    // Without the flag now: `/` is the reference, so this is the same storage.
    f.commit_on(f.walk().unwrap(), local, false).unwrap();
    assert_eq!(f.scans(), 3);
}

/// Mounting something *over* a root genuinely changes what is there.
/// Recording it is right; refusing would lock the root out forever.
#[test]
fn a_new_mount_over_the_root_is_recorded() {
    let mut f = Fixture::new();
    f.write("a.bin", 2 << 20);
    f.commit_on(f.walk().unwrap(), mount(Path::new("/"), "ext4", "/dev/sda1"), false).unwrap();
    f.commit_on(f.walk().unwrap(), mount(&f.root(), "cifs", "//nas/media"), false).unwrap();
    assert_eq!(f.scans(), 2);
}

/// A healthy NAS gets a new mount id and may come back under a different
/// source spelling after every reboot. Neither is a missing mount.
#[test]
fn a_remounted_nas_is_the_same_storage() {
    let mut f = Fixture::new();
    f.write("a.bin", 2 << 20);
    f.commit_on(f.walk().unwrap(), mount(&f.root(), "cifs", "//nas/media"), false).unwrap();
    let mut again = mount(&f.root(), "cifs", "//192.168.1.5/media");
    again.mount_id = 999;
    f.commit_on(f.walk().unwrap(), again, false).unwrap();
    assert_eq!(f.scans(), 2);
}

/// Measured before the fix: an unreadable root walked as an empty one, and
/// the scan recorded 18 MiB going to 0 B, every file deleted.
#[test]
#[cfg(unix)]
fn an_unreadable_root_is_refused_rather_than_recorded_as_empty() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        eprintln!("skipped: permissions do not stop root");
        return;
    }
    let mut f = Fixture::new();
    f.write("Movies/a.mkv", 3 << 20);
    let r = f.walk().unwrap();
    let m = r.stats.root_mount.clone().expect("this machine has a mount table");
    f.commit_on(r, m, false).unwrap();

    let root = f.root();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o000)).unwrap();
    let res = f.walk();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

    let e = res.expect_err("an unreadable root produced a walk");
    assert!(is_storage_unavailable(&e), "refused for the wrong reason: {e:#}");
    assert!(format!("{e:#}").contains("not an empty one"), "{e:#}");
    assert_eq!(f.scans(), 1);
    assert_eq!(f.dead(), 0);
}

/// Every scan says which filesystem it was taken on, or the next one has
/// nothing to compare against.
#[test]
fn a_real_scan_records_the_filesystem_it_was_taken_on() {
    let mut f = Fixture::new();
    f.write("a.bin", 1 << 20);
    let r = f.walk().unwrap();
    let m = r.stats.root_mount.clone().expect("this machine has a mount table");
    assert!(f.root().starts_with(&m.mount_point), "{m:?} does not contain the root");
    f.commit_on(r, m.clone(), false).unwrap();

    let (mp, fstype): (Vec<u8>, String) = f
        .store
        .conn
        .query_row("SELECT mount_point, fstype FROM scan ORDER BY scan_id DESC LIMIT 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(mp, m.mount_point.as_os_str().as_encoded_bytes());
    assert_eq!(fstype, m.fstype);
}

/// A v2 database gains the columns without losing a row, and its old scans —
/// which never recorded a mount — do not block the first new one.
#[test]
fn a_v2_database_gains_the_mount_columns() {
    let dir = tempfile::Builder::new().prefix("dutime-migr3-").tempdir().unwrap();
    let path = dir.path().join("old.db");
    {
        let store = Store::open(&path).unwrap();
        let id = store.ensure_root(Path::new("/srv/nas")).unwrap();
        store
            .conn
            .execute_batch(&format!(
                "INSERT INTO scan (root_id, started_at, status, incl_bytes) VALUES ({id}, 1, 'ok', 5);
                 ALTER TABLE scan DROP COLUMN mount_point;
                 ALTER TABLE scan DROP COLUMN fstype;
                 ALTER TABLE scan DROP COLUMN mount_source;
                 UPDATE meta SET v = 2 WHERE k = 'schema_version';"
            ))
            .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let (n, mp): (i64, Option<Vec<u8>>) = store
        .conn
        .query_row("SELECT COUNT(*), MAX(mount_point) FROM scan", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!(n, 1, "the migration lost scans");
    assert_eq!(mp, None, "an old scan claims to know its mount");
    let v: i64 = store
        .conn
        .query_row("SELECT v FROM meta WHERE k = 'schema_version'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, dutime::store::SCHEMA_VERSION);
}
