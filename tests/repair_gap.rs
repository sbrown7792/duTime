//! `repair_gap` must leave a history indistinguishable from one where the
//! missing-storage scans never happened.
//!
//! The oracle is direct: one sequence of real walks, each committed to two
//! stores. *Clean* never sees the scans of the bare directory. *Dirty* does,
//! exactly as a pre-0.5.15 daemon would have recorded them. After repairing
//! dirty, every scan both stores share must agree on every path's sizes, every
//! path's event history must be identical once scan ids are lined up, and a
//! scan committed after the repair must land identically in both.

use dutime::model::Kind;
use dutime::scan::walker::{ScanOptions, ScanResult, scan};
use dutime::store::commit::{CommitOptions, commit_scan, verify_current_size};
use dutime::store::repair::repair_gap;
use dutime::store::snapshot::Snapshot;
use dutime::store::{Store, query};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const MIB: usize = 1 << 20;

struct Twin {
    clean: Store,
    dirty: Store,
    dir: tempfile::TempDir,
    stash: tempfile::TempDir,
    clean_root: i64,
    dirty_root: i64,
    clock: i64,
    /// Scan ids per step: (clean, dirty). `None` on clean for a gap scan.
    steps: Vec<(Option<i64>, i64)>,
    opts: CommitOptions,
}

impl Twin {
    fn new() -> Self {
        fs::create_dir_all("target/fixtures").unwrap();
        let dir = tempfile::Builder::new().prefix("dutime-gap-").tempdir_in("target/fixtures").unwrap();
        let stash = tempfile::Builder::new().prefix("dutime-stash-").tempdir_in("target/fixtures").unwrap();
        let clean = Store::open_in_memory().unwrap();
        let dirty = Store::open_in_memory().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let clean_root = clean.ensure_root(&root).unwrap();
        let dirty_root = dirty.ensure_root(&root).unwrap();
        // Keyframes every other scan, so some land inside the gap and some on
        // the good scan — both must be handled.
        let opts = CommitOptions { checkpoint_every_scans: 2, checkpoint_min_bytes: 0, ..Default::default() };
        Self { clean, dirty, dir, stash, clean_root, dirty_root, clock: 1_700_000_000, steps: vec![], opts }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn write(&self, rel: &str, bytes: usize) {
        let p = self.root().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![3u8; bytes]).unwrap();
    }

    fn rm(&self, rel: &str) {
        let p = self.root().join(rel);
        if p.is_dir() { fs::remove_dir_all(p).unwrap() } else { fs::remove_file(p).unwrap() }
    }

    fn walk(&self) -> ScanResult {
        let mut o = ScanOptions::new(self.root());
        o.threads = 2;
        scan(&o).unwrap()
    }

    fn commit(store: &mut Store, root_id: i64, root: &Path, r: &ScanResult, at: i64, opts: &CommitOptions) -> i64 {
        let roll = r.tree.rollup();
        commit_scan(store, root_id, root, &r.tree, &roll, &r.stats, at, 10, opts).unwrap().scan_id
    }

    /// A normal scan: both stores see it.
    fn both(&mut self) {
        let r = self.walk();
        self.clock += 3600;
        let root = self.root();
        let c = Self::commit(&mut self.clean, self.clean_root, &root, &r, self.clock, &self.opts);
        let d = Self::commit(&mut self.dirty, self.dirty_root, &root, &r, self.clock, &self.opts);
        self.steps.push((Some(c), d));
    }

    /// The storage goes missing: everything moves out of sight, leaving what
    /// sits on the bare directory, and only the dirty store records a scan.
    fn gap(&mut self, bare: &[&str]) -> i64 {
        let root = self.root();
        for e in fs::read_dir(&root).unwrap() {
            let e = e.unwrap();
            fs::rename(e.path(), self.stash.path().join(e.file_name())).unwrap();
        }
        for b in bare {
            if let Some(d) = b.strip_suffix('/') {
                fs::create_dir_all(root.join(d)).unwrap();
            } else {
                // Big enough to be tracked in its own right, so it gets a
                // path row the repair has to remove.
                self.write(b, 2 * MIB);
            }
        }
        let r = self.walk();
        self.clock += 3600;
        let d = Self::commit(&mut self.dirty, self.dirty_root, &root, &r, self.clock, &self.opts);
        self.steps.push((None, d));
        // Put the real tree back, replacing whatever the bare directory held.
        for e in fs::read_dir(&root).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() { fs::remove_dir_all(p).unwrap() } else { fs::remove_file(p).unwrap() }
        }
        for e in fs::read_dir(self.stash.path()).unwrap() {
            let e = e.unwrap();
            fs::rename(e.path(), root.join(e.file_name())).unwrap();
        }
        d
    }
}

/// rel path -> (kind, own bytes, own blocks, own files, incl bytes, incl blocks)
fn tree_at(store: &Store, root_id: i64, scan: i64) -> BTreeMap<PathBuf, (Kind, i64, i64, i64, i64, i64)> {
    let s = Snapshot::load(store, root_id, scan).unwrap();
    (0..s.ids.len() as u32)
        .map(|i| {
            let k = i as usize;
            (s.path_of(i), (s.kind[k], s.own_bytes[k], s.own_blocks[k], s.own_files[k], s.incl_bytes[k], s.incl_blocks[k]))
        })
        .collect()
}

/// (step, own bytes, own blocks, own files, d_bytes, d_blocks, flags)
type Event = (usize, i64, i64, i64, i64, i64, i64);
type Row = (i64, i64, i64, i64, i64, i64, i64, i64);

/// Every event in the store, keyed by the path's full name, with scan ids
/// replaced by step numbers so the two stores can be compared.
fn history(store: &Store, root_id: i64, step_of: &dyn Fn(i64) -> usize) -> BTreeMap<PathBuf, Vec<Event>> {
    let mut st = store
        .conn
        .prepare(
            "SELECT e.path_id, e.scan_id, e.own_bytes, e.own_blocks, e.own_files, e.d_bytes, e.d_blocks, e.flags
             FROM size_event e JOIN path p USING (path_id) WHERE p.root_id = ?1 ORDER BY e.scan_id",
        )
        .unwrap();
    let rows: Vec<Row> = st
        .query_map([root_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut out: BTreeMap<PathBuf, Vec<_>> = BTreeMap::new();
    for (pid, s, ob, ok, of, db, dk, fl) in rows {
        // Names, not ids: the ids legitimately differ between the stores.
        let name = query::full_path(store, pid).unwrap();
        out.entry(name).or_default().push((step_of(s), ob, ok, of, db, dk, fl));
    }
    out
}

/// Path name -> (step born, step died), for every path the store has had.
fn lives(store: &Store, root_id: i64, step_of: &dyn Fn(i64) -> usize) -> Vec<(PathBuf, usize, Option<usize>)> {
    let mut st = store.conn.prepare("SELECT path_id, born_scan, died_scan FROM path WHERE root_id = ?1").unwrap();
    let mut v: Vec<_> = st
        .query_map([root_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .map(|(pid, b, d)| (query::full_path(store, pid).unwrap(), step_of(b), d.map(step_of)))
        .collect();
    v.sort();
    v
}

fn assert_consistent(store: &Store, root_id: i64) {
    assert!(verify_current_size(store, root_id).unwrap().is_empty(), "current_size drifted");
    let root_pid: i64 = store
        .conn
        .query_row("SELECT path_id FROM path WHERE root_id = ?1 AND parent_id IS NULL", [root_id], |r| r.get(0))
        .unwrap();
    let mut st = store
        .conn
        .prepare("SELECT scan_id, incl_bytes, incl_blocks FROM scan WHERE root_id = ?1 AND status IN ('ok','partial')")
        .unwrap();
    let scans: Vec<(i64, i64, i64)> =
        st.query_map([root_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect();
    for (s, b, k) in scans {
        assert_eq!(query::incl_at(store, root_pid, s).unwrap(), (b, k), "checkpoint+delta disagrees with the walk at scan {s}");
        assert_eq!(query::incl_at_naive(store, root_pid, s).unwrap(), (b, k), "replay disagrees with the walk at scan {s}");
    }
}

/// Build the history, with real change on every side of the gap.
fn scenario(t: &mut Twin, bad_scans: usize) -> (i64, i64) {
    // Before.
    t.write("Movies/Alien/alien.mkv", 3 * MIB);
    t.write("Movies/Alien/alien.srt", 2000);
    t.write("Movies/Brazil/brazil.mkv", 2 * MIB);
    t.write("TV/Show/s01e01.mkv", 2 * MIB);
    t.write("TV/Show/s01e02.mkv", 2 * MIB);
    t.write("TV/Doomed/x.mkv", 2 * MIB);
    t.write("TV/Doomed/deep/y.mkv", 2 * MIB);
    t.write("Music/small.flac", 900_000); // below the tracking threshold
    t.write("Music/kind-flip", 2 * MIB); // a file now, a directory later
    t.write("readme.txt", 100);
    fs::hard_link(t.root().join("Movies/Brazil/brazil.mkv"), t.root().join("Movies/brazil-link.mkv")).unwrap();
    t.both();
    t.write("TV/Show/s01e03.mkv", 2 * MIB);
    t.both();

    // The gap. The bare directory holds what a real one holds: a few empty
    // directories with the same names, and something that only ever lived
    // there.
    let first_bad = t.gap(&["Movies/", "TV/", "Music/", "stray-on-bare-disk.mkv"]);
    let mut last_bad = first_bad;
    for _ in 1..bad_scans {
        last_bad = t.gap(&["Movies/", "only-in-second-gap-scan/"]);
    }

    // Real change while the storage was out of sight, first seen by `good`.
    t.write("Movies/Alien/alien.mkv", 5 * MIB); // grew
    t.rm("Movies/Brazil"); // deleted, hardlink partner left behind
    t.write("Movies/Casablanca/c.mkv", 4 * MIB); // new directory
    t.rm("TV/Doomed"); // a whole subtree gone
    t.write("Music/small.flac", 1_500_000); // crosses the threshold
    t.rm("Music/kind-flip");
    t.write("Music/kind-flip/inner.mkv", 2 * MIB); // file -> directory
    t.both();

    // After: history that was recorded against the post-gap ids.
    t.write("TV/Show/s01e04.mkv", 2 * MIB);
    t.rm("readme.txt");
    t.both();
    (first_bad, last_bad)
}

fn check_twins(t: &Twin) {
    // Map each store's scan ids to step numbers.
    let clean_step = |s: i64| t.steps.iter().position(|(c, _)| *c == Some(s)).unwrap();
    let dirty_step = |s: i64| t.steps.iter().position(|(_, d)| *d == s).unwrap();

    for (i, (c, d)) in t.steps.iter().enumerate() {
        let Some(c) = c else { continue };
        assert_eq!(
            tree_at(&t.clean, t.clean_root, *c),
            tree_at(&t.dirty, t.dirty_root, *d),
            "the trees disagree at step {i}"
        );
    }
    assert_eq!(
        history(&t.clean, t.clean_root, &clean_step),
        history(&t.dirty, t.dirty_root, &dirty_step),
        "a path's event history differs from the store that never saw the gap"
    );
    assert_eq!(
        lives(&t.clean, t.clean_root, &clean_step),
        lives(&t.dirty, t.dirty_root, &dirty_step),
        "a path was born or died at a different point"
    );
    assert_consistent(&t.dirty, t.dirty_root);
}

#[test]
fn a_repaired_gap_is_indistinguishable_from_no_gap() {
    let mut t = Twin::new();
    let (first, last) = scenario(&mut t, 1);
    let rep = repair_gap(&t.dirty, t.dirty_root, first, last, true).unwrap();
    assert!(rep.applied);
    assert!(rep.rejoined > 0, "{rep:?}");
    assert_eq!(rep.retired.len(), 1, "{rep:?}");
    check_twins(&t);

    // The repaired store is a sound base for what comes next.
    t.write("Movies/Alien/alien.mkv", 6 * MIB);
    t.write("TV/new.mkv", 2 * MIB);
    t.both();
    check_twins(&t);
}

/// Several scans in a row can see the bare directory — a weekend outage —
/// each with something different on it.
#[test]
fn a_gap_of_several_scans_is_repaired_as_one() {
    let mut t = Twin::new();
    let (first, last) = scenario(&mut t, 3);
    assert!(last > first);
    let rep = repair_gap(&t.dirty, t.dirty_root, first, last, true).unwrap();
    assert_eq!(rep.retired.len(), 3, "{rep:?}");
    check_twins(&t);
}

/// A dry run does the whole thing, verifies it, and writes nothing.
#[test]
fn a_dry_run_changes_nothing() {
    let mut t = Twin::new();
    let (first, last) = scenario(&mut t, 1);
    let snapshot = |s: &Store| -> (i64, i64, i64, String) {
        s.conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM size_event), (SELECT COUNT(*) FROM path),
                        (SELECT COUNT(*) FROM checkpoint), (SELECT group_concat(status) FROM scan)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    };
    let before = snapshot(&t.dirty);
    let rep = repair_gap(&t.dirty, t.dirty_root, first, last, false).unwrap();
    assert!(!rep.applied);
    assert!(rep.rejoined > 0 && !rep.verified.is_empty(), "the dry run did not do the work: {rep:?}");
    assert_eq!(snapshot(&t.dirty), before, "a dry run wrote to the database");
}

/// No good scan after the gap yet: nothing to rebuild from, so refuse.
#[test]
fn it_refuses_without_a_good_scan_after_the_gap() {
    let mut t = Twin::new();
    t.write("a/b.mkv", 2 * MIB);
    t.both();
    let bad = t.gap(&["a/"]);
    let e = repair_gap(&t.dirty, t.dirty_root, bad, bad, true).unwrap_err();
    assert!(format!("{e:#}").contains("no good scan after the gap"), "{e:#}");
}

/// The gap scans stay visible as what they were, not silently deleted.
#[test]
fn the_gap_scans_are_retired_with_a_reason() {
    let mut t = Twin::new();
    let (first, last) = scenario(&mut t, 1);
    repair_gap(&t.dirty, t.dirty_root, first, last, true).unwrap();
    let (status, err): (String, String) = t
        .dirty
        .conn
        .query_row("SELECT status, err FROM scan WHERE scan_id = ?1", [first], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!(status, "aborted");
    assert!(err.contains("storage was missing"), "{err}");
}
