//! Undoing scans that recorded a root's storage as emptied.
//!
//! Before 0.5.15 a scan that ran while a root's mount was missing walked the
//! empty directory underneath it and recorded everything as deleted. The next
//! scan, with the mount back, recorded everything as *new*: fresh path ids, so
//! every file's history was cut in two, and every window spanning the gap
//! reported the whole volume deleted and recreated. `scan::storage` stops that
//! happening; this puts a history that already has it back together.
//!
//! The gap is the run of scans between the last good scan before it (`before`)
//! and the first good one after (`good`). Nothing recorded inside the gap is a
//! real observation, so the repair rewrites it as if those scans had never
//! been committed and `good` had been recorded directly after `before`:
//!
//! 1. **Rejoin identities.** A path that died in the gap and a path born by
//!    `good` with the same parent, name and kind are one file. The newer id's
//!    events, keyframes and children move to the older id, which comes back to
//!    life; the newer row is removed. Done shallowest-first, so a directory is
//!    rejoined before its contents look for their parent.
//! 2. **Collapse the gap.** Every event in `(before, good]` for this root is
//!    discarded and replaced by the single change from `before` to `good`:
//!    a size change where both exist, `BORN` for what is genuinely new, one
//!    `GONE`/`SUBTREE_GONE` at the top of what is genuinely gone. Paths that
//!    only ever existed inside the gap — things on the bare directory — go.
//! 3. **Retire the gap scans.** Marked `aborted`, with a reason, so the
//!    diagnostics page still shows that they happened.
//! 4. **Rebuild `current_size`** for the root from the rewritten events.
//!
//! Then it checks its own work before committing: at `before` and at every
//! scan from `good` on, the root's total from checkpoint-plus-delta *and* from
//! a full replay must equal what the walk measured at the time. Those totals
//! were taken from real walks and are untouched by the repair, so they are an
//! independent answer key. Any mismatch rolls the whole thing back. A dry run
//! does all of this and rolls back regardless.

use super::{Store, USABLE_SCAN};
use crate::model::{PathId, RootId, ScanId, flags};
use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};

/// What a repair found and did (or, in a dry run, would do).
#[derive(Debug, Default, Clone)]
pub struct GapRepair {
    pub root_id: RootId,
    /// The last good scan before the gap, and its measured total.
    pub before: (ScanId, i64),
    /// The first good scan after the gap, and its measured total.
    pub good: (ScanId, i64),
    /// The usable scans retired as `aborted`, with the totals they recorded.
    pub retired: Vec<(ScanId, i64)>,
    /// Paths reunited with the history they had before the gap.
    pub rejoined: usize,
    /// Paths genuinely new between `before` and `good`.
    pub new_at_good: usize,
    /// Paths genuinely deleted between `before` and `good`, of which `gone_tops`
    /// head a deleted subtree and carry its event.
    pub gone_at_good: usize,
    pub gone_tops: usize,
    /// Paths that existed only inside the gap, removed outright.
    pub gap_only: usize,
    pub events_removed: usize,
    pub events_written: usize,
    /// Scans whose recomputed totals were checked against the walk.
    pub verified: Vec<ScanId>,
    pub applied: bool,
}

#[derive(Debug, Clone)]
struct P {
    parent: Option<PathId>,
    name: Vec<u8>,
    kind: i64,
    depth: i64,
    born: ScanId,
    died: Option<ScanId>,
}

impl P {
    fn alive_at(&self, s: ScanId) -> bool {
        self.born <= s && self.died.is_none_or(|d| d > s)
    }
}

type Own = (i64, i64, i64, i64); // bytes, blocks, files, flags

/// Repair the gap whose bad scans run from `first_bad` to `last_bad`.
///
/// `apply = false` is a dry run: the full repair and its verification run
/// inside a transaction that is then rolled back.
pub fn repair_gap(
    store: &Store,
    root_id: RootId,
    first_bad: ScanId,
    last_bad: ScanId,
    apply: bool,
) -> Result<GapRepair> {
    store.conn.execute_batch("BEGIN IMMEDIATE")?;
    let r = run(store, root_id, first_bad, last_bad);
    match r {
        Ok(mut rep) if apply => {
            store.conn.execute_batch("COMMIT")?;
            rep.applied = true;
            Ok(rep)
        }
        Ok(rep) => {
            store.conn.execute_batch("ROLLBACK")?;
            Ok(rep)
        }
        Err(e) => {
            let _ = store.conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn run(store: &Store, root_id: RootId, first_bad: ScanId, last_bad: ScanId) -> Result<GapRepair> {
    let c = &store.conn;
    if first_bad > last_bad {
        bail!("the first bad scan ({first_bad}) comes after the last ({last_bad})");
    }
    for s in [first_bad, last_bad] {
        let owner: Option<RootId> = c
            .query_row("SELECT root_id FROM scan WHERE scan_id = ?1", [s], |r| r.get(0))
            .optional()?;
        match owner {
            Some(o) if o == root_id => {}
            Some(_) => bail!("scan {s} belongs to a different root"),
            None => bail!("there is no scan {s}"),
        }
    }

    let before: (ScanId, i64) = c
        .query_row(
            &format!(
                "SELECT scan_id, incl_bytes FROM scan WHERE root_id = ?1 AND scan_id < ?2
                 AND {USABLE_SCAN} ORDER BY scan_id DESC LIMIT 1"
            ),
            params![root_id, first_bad],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .context("there is no good scan before the gap to rebuild from")?;
    let good: (ScanId, i64) = c
        .query_row(
            &format!(
                "SELECT scan_id, incl_bytes FROM scan WHERE root_id = ?1 AND scan_id > ?2
                 AND {USABLE_SCAN} ORDER BY scan_id LIMIT 1"
            ),
            params![root_id, last_bad],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .context("there is no good scan after the gap yet; wait for the next scan with the storage back")?;
    let (b0, g) = (before.0, good.0);

    let mut rep = GapRepair { root_id, before, good, ..Default::default() };
    rep.retired = c
        .prepare(&format!(
            "SELECT scan_id, COALESCE(incl_bytes, 0) FROM scan
             WHERE root_id = ?1 AND scan_id > ?2 AND scan_id < ?3 AND {USABLE_SCAN}
             ORDER BY scan_id"
        ))?
        .query_map(params![root_id, b0, g], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;

    // ── load the root's dictionary, every path it has ever had ───────────
    let mut paths: HashMap<PathId, P> = HashMap::new();
    {
        let mut st = c.prepare(
            "SELECT path_id, parent_id, name, kind, depth, born_scan, died_scan
             FROM path WHERE root_id = ?1",
        )?;
        let rows = st.query_map([root_id], |r| {
            Ok((
                r.get::<_, PathId>(0)?,
                P {
                    parent: r.get(1)?,
                    name: r.get(2)?,
                    kind: r.get(3)?,
                    depth: r.get(4)?,
                    born: r.get(5)?,
                    died: r.get(6)?,
                },
            ))
        })?;
        for row in rows {
            let (id, p) = row?;
            paths.insert(id, p);
        }
    }
    let mut children: HashMap<PathId, Vec<PathId>> = HashMap::new();
    for (&id, p) in &paths {
        if let Some(par) = p.parent {
            children.entry(par).or_default().push(id);
        }
    }

    // ── 1. rejoin identities ─────────────────────────────────────────────
    //
    // An old path: alive at `before`, died inside the gap. A new path: born
    // inside the gap or at `good`, and alive at `good`. Among paths alive at
    // one instant (parent, name) is unique, so the key below cannot collide;
    // if it ever did, the database is not in the shape this code understands.
    let mut olds: HashMap<(Option<PathId>, Vec<u8>, i64), PathId> = HashMap::new();
    for (&id, p) in &paths {
        if p.alive_at(b0) && p.died.is_some_and(|d| d > b0 && d < g) {
            let key = (p.parent, p.name.clone(), p.kind);
            if olds.insert(key, id).is_some() {
                bail!("two paths share a parent and a name before the gap (one is {id})");
            }
        }
    }
    let mut news: Vec<PathId> = paths
        .iter()
        .filter(|(_, p)| p.born > b0 && p.born <= g && p.alive_at(g))
        .map(|(&id, _)| id)
        .collect();
    news.sort_by_key(|id| (paths[id].depth, *id));

    let mut merges: Vec<(PathId, PathId)> = Vec::new();
    let mut map: HashMap<PathId, PathId> = HashMap::new();
    for n in news {
        let p = &paths[&n];
        let parent = p.parent.map(|x| map.get(&x).copied().unwrap_or(x));
        if let Some(o) = olds.remove(&(parent, p.name.clone(), p.kind)) {
            map.insert(n, o);
            merges.push((n, o));
        }
    }

    let has_moves: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM move_event)", [], |r| r.get(0))?;
    {
        let mut re_ev = c.prepare("UPDATE size_event SET path_id = ?2 WHERE path_id = ?1")?;
        let mut re_cp = c.prepare("UPDATE checkpoint SET path_id = ?2 WHERE path_id = ?1")?;
        let mut re_kids = c.prepare("UPDATE path SET parent_id = ?2 WHERE parent_id = ?1")?;
        let mut del_cur = c.prepare("DELETE FROM current_size WHERE path_id = ?1")?;
        let mut del_path = c.prepare("DELETE FROM path WHERE path_id = ?1")?;
        let mut set_died = c.prepare("UPDATE path SET died_scan = ?2 WHERE path_id = ?1")?;
        for &(n, o) in &merges {
            // A collision here would mean the two lives overlap, which the
            // selection above rules out; the primary key would refuse it and
            // the whole repair would roll back rather than merge wrongly.
            re_ev.execute(params![n, o])?;
            re_cp.execute(params![n, o])?;
            if has_moves {
                c.execute("UPDATE move_event SET from_path_id = ?2 WHERE from_path_id = ?1", params![n, o])?;
                c.execute("UPDATE move_event SET to_path_id = ?2 WHERE to_path_id = ?1", params![n, o])?;
            }
            // Children first, then the row: the newer row must be gone before
            // the older one is live again, or the two would briefly share a
            // live (parent, name).
            re_kids.execute(params![n, o])?;
            del_cur.execute([n])?;
            del_path.execute([n])?;
            let died = paths[&n].died;
            set_died.execute(params![o, died])?;

            let moved = children.remove(&n).unwrap_or_default();
            for k in &moved {
                if let Some(kp) = paths.get_mut(k) {
                    kp.parent = Some(o);
                }
            }
            children.entry(o).or_default().extend(moved);
            paths.get_mut(&o).expect("old path").died = died;
            paths.remove(&n);
        }
    }
    rep.rejoined = merges.len();

    // ── 2. collapse the gap ──────────────────────────────────────────────
    let in_window: HashSet<PathId> = {
        let mut st = c.prepare(
            "SELECT DISTINCT e.path_id FROM size_event e JOIN path p USING (path_id)
             WHERE p.root_id = ?1 AND e.scan_id > ?2 AND e.scan_id <= ?3",
        )?;
        let rows = st.query_map(params![root_id, b0, g], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let touched: Vec<PathId> = paths
        .iter()
        .filter(|(id, p)| {
            (p.born > b0 && p.born <= g)
                || p.died.is_some_and(|d| d > b0 && d <= g)
                || in_window.contains(id)
        })
        .map(|(&id, _)| id)
        .collect();

    // Read every before/after state *before* deleting anything.
    let last_at = |id: PathId, s: ScanId| -> Result<Option<Own>> {
        Ok(c.query_row(
            "SELECT own_bytes, own_blocks, own_files, flags FROM size_event
             WHERE path_id = ?1 AND scan_id <= ?2 ORDER BY scan_id DESC LIMIT 1",
            params![id, s],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?)
    };
    let mut s0: HashMap<PathId, Own> = HashMap::new();
    let mut s1: HashMap<PathId, Own> = HashMap::new();
    for &id in &touched {
        let p = &paths[&id];
        if p.alive_at(b0) {
            s0.insert(id, last_at(id, b0)?.with_context(|| format!("path {id} has no size before the gap"))?);
        }
        if p.alive_at(g) {
            s1.insert(id, last_at(id, g)?.with_context(|| format!("path {id} has no size at scan {g}"))?);
        }
    }

    rep.events_removed = c.execute(
        "DELETE FROM size_event WHERE scan_id > ?2 AND scan_id <= ?3
           AND path_id IN (SELECT path_id FROM path WHERE root_id = ?1)",
        params![root_id, b0, g],
    )?;
    c.execute(
        "DELETE FROM checkpoint WHERE scan_id > ?2 AND scan_id < ?3
           AND path_id IN (SELECT path_id FROM path WHERE root_id = ?1)",
        params![root_id, b0, g],
    )?;

    const KEEP: i64 = flags::SPARSE | flags::HARDLINK_DEDUPED;
    let mut writes: Vec<(PathId, i64, i64, i64, i64, i64, i64)> = Vec::new();
    let mut set_born: Vec<PathId> = Vec::new();
    let mut set_dead: Vec<PathId> = Vec::new();
    let mut doomed: Vec<PathId> = Vec::new();

    for &id in &touched {
        let p = &paths[&id];
        match (p.alive_at(b0), p.alive_at(g)) {
            (true, true) => {
                let (a, b) = (s0[&id], s1[&id]);
                if (a.0, a.1, a.2) != (b.0, b.1, b.2) {
                    writes.push((id, b.0, b.1, b.2, b.0 - a.0, b.1 - a.1, b.3 & KEEP));
                }
            }
            (false, true) => {
                let b = s1[&id];
                set_born.push(id);
                writes.push((id, b.0, b.1, b.2, b.0, b.1, flags::BORN | (b.3 & KEEP)));
                rep.new_at_good += 1;
            }
            (true, false) => {
                set_dead.push(id);
                rep.gone_at_good += 1;
                // Only the top of a deleted subtree carries the event, with the
                // whole subtree's size — exactly as a commit writes it.
                let parent_alive = p.parent.is_none_or(|x| paths.get(&x).is_some_and(|pp| pp.alive_at(g)));
                if parent_alive {
                    let mut stack = vec![id];
                    let (mut lost_b, mut lost_k, mut n) = (0i64, 0i64, 0usize);
                    while let Some(x) = stack.pop() {
                        if !paths.get(&x).is_some_and(|xp| xp.alive_at(b0)) {
                            continue;
                        }
                        let own = match s0.get(&x) {
                            Some(o) => *o,
                            // A descendant untouched by the gap still had a
                            // size at `before`; it simply had no event inside.
                            None => last_at(x, b0)?.with_context(|| format!("path {x} has no size before the gap"))?,
                        };
                        lost_b += own.0;
                        lost_k += own.1;
                        n += 1;
                        stack.extend(children.get(&x).into_iter().flatten().copied());
                    }
                    let fl = if n > 1 { flags::SUBTREE_GONE } else { flags::GONE };
                    writes.push((id, 0, 0, 0, -lost_b, -lost_k, fl));
                    rep.gone_tops += 1;
                }
            }
            (false, false) => doomed.push(id),
        }
    }

    {
        let mut born = c.prepare("UPDATE path SET born_scan = ?2 WHERE path_id = ?1")?;
        for id in &set_born {
            born.execute(params![id, g])?;
        }
        // Descendants of a deleted path die with it at `good`, not at some
        // scan inside the gap that is about to stop counting.
        let mut died = c.prepare("UPDATE path SET died_scan = ?2 WHERE path_id = ?1")?;
        for id in &set_dead {
            died.execute(params![id, g])?;
        }
        let mut ins = c.prepare(
            "INSERT INTO size_event
               (path_id, scan_id, own_bytes, own_blocks, own_files, d_bytes, d_blocks, flags)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for &(id, ob, ok, of, db, dk, fl) in &writes {
            ins.execute(params![id, g, ob, ok, of, db, dk, fl])?;
        }
        rep.events_written = writes.len();

        // Things that only ever existed on the bare directory. Deepest first,
        // so no row is removed while a child still points at it.
        doomed.sort_by_key(|id| std::cmp::Reverse(paths[id].depth));
        let mut del_cp = c.prepare("DELETE FROM checkpoint WHERE path_id = ?1")?;
        let mut del_cur = c.prepare("DELETE FROM current_size WHERE path_id = ?1")?;
        let mut del_path = c.prepare("DELETE FROM path WHERE path_id = ?1")?;
        for id in &doomed {
            del_cp.execute([id])?;
            del_cur.execute([id])?;
            del_path.execute([id])?;
        }
        rep.gap_only = doomed.len();
    }

    // ── 3. retire the gap's scans ────────────────────────────────────────
    c.execute(
        &format!(
            "UPDATE scan SET status = 'aborted', n_events = 0,
               err = 'the root''s storage was missing, so this scan saw the empty directory \
                      underneath it; removed by `dutime repair-gap`'
             WHERE root_id = ?1 AND scan_id > ?2 AND scan_id < ?3 AND {USABLE_SCAN}"
        ),
        params![root_id, b0, g],
    )?;
    c.execute(
        "UPDATE scan SET n_events = (SELECT COUNT(*) FROM size_event e JOIN path p USING (path_id)
                                     WHERE e.scan_id = ?2 AND p.root_id = ?1)
         WHERE scan_id = ?2",
        params![root_id, g],
    )?;

    // ── 4. rebuild current_size from the rewritten events ────────────────
    c.execute(
        "DELETE FROM current_size WHERE path_id IN (SELECT path_id FROM path WHERE root_id = ?1)",
        [root_id],
    )?;
    c.execute(
        "INSERT INTO current_size (path_id, own_bytes, own_blocks, own_files)
         SELECT path_id, own_bytes, own_blocks, own_files FROM (
           SELECT e.path_id, e.own_bytes, e.own_blocks, e.own_files,
                  ROW_NUMBER() OVER (PARTITION BY e.path_id ORDER BY e.scan_id DESC) rn
           FROM size_event e JOIN path p USING (path_id)
           WHERE p.root_id = ?1 AND p.died_scan IS NULL
         ) WHERE rn = 1",
        [root_id],
    )?;

    // ── 5. check against what the walks measured ─────────────────────────
    let no_size: i64 = c.query_row(
        "SELECT COUNT(*) FROM path p LEFT JOIN current_size s USING (path_id)
         WHERE p.root_id = ?1 AND p.died_scan IS NULL AND s.path_id IS NULL",
        [root_id],
        |r| r.get(0),
    )?;
    if no_size > 0 {
        bail!("verification failed: {no_size} live path(s) have no recorded size");
    }
    let drifted = super::commit::verify_current_size(store, root_id)?;
    if !drifted.is_empty() {
        bail!("verification failed: current sizes disagree with the events for {} path(s)", drifted.len());
    }
    let root_pid: PathId = c.query_row(
        "SELECT path_id FROM path WHERE root_id = ?1 AND parent_id IS NULL",
        [root_id],
        |r| r.get(0),
    )?;
    let mut check: Vec<(ScanId, i64, i64)> = vec![];
    {
        let mut st = c.prepare(&format!(
            "SELECT scan_id, incl_bytes, incl_blocks FROM scan
             WHERE root_id = ?1 AND (scan_id = ?2 OR scan_id >= ?3) AND {USABLE_SCAN}
             ORDER BY scan_id"
        ))?;
        for row in st.query_map(params![root_id, b0, g], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
            check.push(row?);
        }
    }
    for (s, want_b, want_k) in check {
        let fast = super::query::incl_at(store, root_pid, s)?;
        let replay = super::query::incl_at_naive(store, root_pid, s)?;
        if fast != (want_b, want_k) || replay != (want_b, want_k) {
            bail!(
                "verification failed at scan {s}: the walk measured {want_b} bytes / {want_k} \
                 blocks, the repaired history gives {} / {} (checkpoint+delta) and {} / {} \
                 (replay). Nothing was changed.",
                fast.0, fast.1, replay.0, replay.1
            );
        }
        rep.verified.push(s);
    }
    Ok(rep)
}
