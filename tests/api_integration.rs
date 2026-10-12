//! End-to-end tests against the real axum handlers.
//!
//! These exist because two genuine bugs got through the store-level tests and
//! were only caught by looking at rendered output:
//!
//!  * the stacked-area feed dropped events belonging to paths deleted during
//!    the window, so a band kept bytes that no longer existed;
//!  * the diff treemap sized tiles by their size at the end of the window, so
//!    anything deleted had zero area and disappeared from the picture — losing
//!    exactly the half of the story that `du` can never tell you.
//!
//! Both are invisible unless you check the totals, so both are checked here.

use axum::body::Body;
use axum::http::Request;
use dutime::api::{AppState, router};
use dutime::scan::walker::{ScanOptions, scan};
use dutime::store::Store;
use dutime::store::commit::{CommitOptions, commit_scan};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use tower::ServiceExt;

struct Fixture {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    clock: i64,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        fs::create_dir_all("target/fixtures").unwrap();
        let dir = tempfile::Builder::new()
            .prefix("dutime-api-")
            .tempdir_in("target/fixtures")
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = Store::open_in_memory().unwrap();
        store.ensure_root(&root).unwrap();
        Self {
            _dir: dir,
            root,
            // Anchor to real time: relative windows like "-365d" are resolved
            // against the wall clock inside the handlers, so a fixture stuck
            // in 2023 would make every window look fully covered.
            clock: dutime::cli::now() - 86_400,
            store,
        }
    }

    fn write(&self, rel: &str, n: usize) {
        let p = self.root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::File::create(&p).unwrap().write_all(&vec![b'x'; n]).unwrap();
    }

    fn snapshot(&mut self) {
        let mut o = ScanOptions::new(&self.root);
        o.threads = 2;
        let r = scan(&o).unwrap();
        let roll = r.tree.rollup();
        self.clock += 3600;
        let root_id = self.store.ensure_root(&self.root).unwrap();
        commit_scan(
            &mut self.store, root_id, &self.root, &r.tree, &roll, &r.stats,
            self.clock, 10, &CommitOptions { checkpoint_every_scans: 4, checkpoint_min_bytes: 0, ..Default::default() },
        )
        .unwrap();
    }

    /// Move the populated store into the server state and build the router.
    fn finish(self) -> (Arc<AppState>, std::path::PathBuf) {
        let state = Arc::new(AppState::new(self.store));
        (state, self.root)
    }
}

async fn get(state: &Arc<AppState>, uri: &str) -> Value {
    let app = router(state.clone());
    let res = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 8 << 20).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| panic!("non-JSON response: {}", String::from_utf8_lossy(&bytes)));
    assert!(status.is_success(), "GET {uri} -> {status}: {v}");
    v
}

fn enc(p: &std::path::Path) -> String {
    // Percent-encode just enough for a query string.
    p.display().to_string().replace('%', "%25").replace('&', "%26").replace('+', "%2B")
}

/// Every sample of the stacked area must sum to the tree's recorded total.
///
/// The regression: a directory deleted mid-window emitted its large negative
/// event and then vanished from the end-of-window snapshot, so the attribution
/// walk could not find which band it belonged to and skipped it. The band kept
/// the bytes forever and the stack floated above the real total.
#[tokio::test]
async fn stacked_area_sums_to_the_tree_total_at_every_sample() {
    let mut f = Fixture::new();
    f.write("keep/a.bin", 4 << 20);
    f.write("doomed/big1.bin", 20 << 20);
    f.write("doomed/nested/big2.bin", 30 << 20);
    f.snapshot();
    f.write("keep/b.bin", 8 << 20);
    f.snapshot();
    // Delete a whole subtree mid-window — the case that broke.
    fs::remove_dir_all(f.root.join("doomed")).unwrap();
    f.snapshot();
    f.write("keep/c.bin", 2 << 20);
    f.snapshot();

    let (state, root) = f.finish();
    let series = get(&state, &format!("/api/v1/series?path={}&from=-7d&children=8", enc(&root))).await;
    let scans = get(&state, "/api/v1/scans?limit=500").await;

    let totals: std::collections::HashMap<i64, i64> = scans["scans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["at"].as_i64().unwrap(), s["bytes"].as_i64().unwrap()))
        .collect();

    let times = series["times"].as_array().unwrap();
    let bands = series["bands"].as_array().unwrap();
    assert!(!times.is_empty(), "expected samples");

    for (i, t) in times.iter().enumerate() {
        let t = t.as_i64().unwrap();
        let stacked: i64 = bands
            .iter()
            .map(|b| b["points"][i].as_i64().unwrap())
            .sum();
        let truth = totals[&t];
        assert_eq!(
            stacked, truth,
            "stack != recorded total at sample {i} (t={t}); a deleted subtree's \
             negative delta was probably dropped"
        );
    }
}

/// A deleted directory must still appear in the diff treemap.
///
/// Sizing tiles by their size at the end of the window gives anything deleted
/// zero area, so it silently disappears — losing the "where did 700 MB go?"
/// half of the comparison. Tiles are sized by max(before, after) instead.
#[tokio::test]
async fn diff_treemap_keeps_deleted_directories_visible() {
    let mut f = Fixture::new();
    f.write("stays/a.bin", 4 << 20);
    f.write("vanishes/huge.bin", 64 << 20);
    f.snapshot();
    fs::remove_dir_all(f.root.join("vanishes")).unwrap();
    f.write("stays/b.bin", 8 << 20);
    f.snapshot();

    let (state, _root) = f.finish();
    let scans = get(&state, "/api/v1/scans?limit=500").await;
    let ids: Vec<i64> = scans["scans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["scan_id"].as_i64().unwrap())
        .collect();
    let (first, last) = (ids[0], *ids.last().unwrap());

    let d = get(&state, &format!("/api/v1/diff?from=scan:{first}&to=scan:{last}&depth=3")).await;
    let kids = d["node"]["children"].as_array().expect("children");

    let gone = kids
        .iter()
        .find(|c| c["name"] == "vanishes")
        .expect("the deleted directory must still be present in the diff");
    assert_eq!(gone["gone"], true, "it should be flagged as deleted");
    assert_eq!(gone["after"].as_i64().unwrap(), 0);
    assert!(gone["before"].as_i64().unwrap() >= 64 << 20);
    assert!(
        gone["value"].as_i64().unwrap() >= 64 << 20,
        "its tile must keep the area it used to occupy, not collapse to zero"
    );
    assert!(gone["delta"].as_i64().unwrap() <= -(64 << 20));

    let grew = kids.iter().find(|c| c["name"] == "stays").unwrap();
    assert!(grew["delta"].as_i64().unwrap() > 0);
}

/// Treemap children plus the synthesized extras must account for the parent.
///
/// A treemap whose rectangles do not add up to their container silently
/// misattributes space, which is worse than showing nothing.
#[tokio::test]
async fn treemap_children_account_for_the_whole_parent() {
    let mut f = Fixture::new();
    for i in 0..12 {
        f.write(&format!("d{i}/f.bin"), (2 << 20) + i * 4096);
    }
    // Loose files directly in the root, below the tracking threshold.
    f.write("loose1.txt", 900);
    f.write("loose2.txt", 1200);
    f.snapshot();

    let (state, root) = f.finish();
    // Ask for fewer children than exist, to force both synthesized nodes.
    let t = get(&state, &format!("/api/v1/tree?path={}&depth=1&limit=5", enc(&root))).await;
    let total = t["total"].as_i64().unwrap();
    let sum: i64 = t["node"]["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["value"].as_i64().unwrap())
        .sum();
    assert_eq!(sum, total, "children must sum to the parent; space went missing");

    let names: Vec<&str> = t["node"]["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.iter().any(|n| n.contains("more")), "expected an 'N more' node: {names:?}");
    assert!(names.iter().any(|n| n.contains("files here")), "expected a 'files here' node: {names:?}");
}

/// A window reaching past the first scan must not report the baseline as growth.
#[tokio::test]
async fn gainers_window_clamps_to_the_first_scan() {
    let mut f = Fixture::new();
    f.write("a/big.bin", 50 << 20);
    f.snapshot();
    f.write("a/extra.bin", 3 << 20);
    f.snapshot();

    let (state, _) = f.finish();
    let g = get(&state, "/api/v1/gainers?from=-365d&limit=20").await;
    assert_eq!(g["window_clamped_to_first_scan"], true);

    let results = g["results"].as_array().unwrap();
    let biggest = results.first().map(|r| r["delta"].as_i64().unwrap()).unwrap_or(0);
    assert!(
        biggest < 50 << 20,
        "the baseline's births leaked into the window: reported {biggest} bytes of growth"
    );
}

/// Filenames that are not valid UTF-8 must survive the JSON boundary.
#[tokio::test]
async fn non_utf8_names_round_trip_through_json() {
    use std::os::unix::ffi::OsStrExt;
    let mut f = Fixture::new();
    let weird = std::ffi::OsStr::from_bytes(b"weird-\xff\xfe-dir");
    fs::create_dir_all(f.root.join(weird)).unwrap();
    f.write(&format!("{}/inside.bin", weird.to_string_lossy()), 1);
    // The lossy join above will not have created the real name, so make it here.
    let real = f.root.join(weird);
    fs::create_dir_all(&real).unwrap();
    fs::File::create(real.join("blob.bin")).unwrap().write_all(&vec![b'x'; 2 << 20]).unwrap();
    f.snapshot();

    let (state, root) = f.finish();
    let t = get(&state, &format!("/api/v1/tree?path={}&depth=1&limit=50", enc(&root))).await;
    let kids = t["node"]["children"].as_array().unwrap();
    let odd = kids
        .iter()
        .find(|c| c["lossy"] == true)
        .expect("the non-UTF-8 directory should be reported as lossy");
    assert!(
        odd["name_b64"].is_string(),
        "a lossy name must carry the exact bytes in base64, or the caller can never recover it"
    );
    use base64::Engine;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(odd["name_b64"].as_str().unwrap())
        .unwrap();
    assert_eq!(raw, b"weird-\xff\xfe-dir", "the exact filename bytes must survive");
}

/// Each row's sparkline must end at the size the row reports.
///
/// The sparkline is replayed forward from the window's start while the size
/// comes from the end-of-window snapshot. If those two disagree the trend is
/// decorative rather than true, which is worse than having no trend at all.
#[tokio::test]
async fn listing_sparklines_end_at_the_reported_size() {
    let mut f = Fixture::new();
    f.write("alpha/a.bin", 4 << 20);
    f.write("beta/b.bin", 9 << 20);
    f.write("gamma/c.bin", 2 << 20);
    f.snapshot();
    f.write("alpha/a.bin", 30 << 20);
    f.snapshot();
    f.write("beta/extra.bin", 5 << 20);
    f.snapshot();
    fs::remove_dir_all(f.root.join("gamma")).unwrap();
    f.write("alpha/a.bin", 12 << 20);
    f.snapshot();

    let (state, root) = f.finish();
    let l = get(&state, &format!("/api/v1/listing?path={}&from=-7d&points=16", enc(&root))).await;

    let rows = l["rows"].as_array().unwrap();
    assert!(!rows.is_empty());
    for r in rows {
        let spark = r["spark"].as_array().unwrap();
        assert!(!spark.is_empty(), "{} has no sparkline", r["name"]);
        assert_eq!(
            spark.last().unwrap().as_i64().unwrap(),
            r["size"].as_i64().unwrap(),
            "sparkline for {} does not end at its reported size",
            r["name"]
        );
        assert_eq!(
            r["delta"].as_i64().unwrap(),
            r["size"].as_i64().unwrap() - r["before"].as_i64().unwrap()
        );
    }
}

/// Rows plus the directory's own files must account for the whole directory.
#[tokio::test]
async fn listing_rows_account_for_the_whole_directory() {
    let mut f = Fixture::new();
    for i in 0..6 {
        f.write(&format!("d{i}/f.bin"), (3 << 20) + i);
    }
    // Loose files in the root, below the tracking threshold.
    f.write("note.txt", 4096);
    f.write("other.txt", 8192);
    f.snapshot();

    let (state, root) = f.finish();
    let l = get(&state, &format!("/api/v1/listing?path={}&from=-7d", enc(&root))).await;

    let rows: i64 = l["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["size"].as_i64().unwrap())
        .sum();
    let own = l["own"]["size"].as_i64().unwrap();
    assert!(own > 0, "loose files should be reported as the directory's own");
    assert_eq!(
        rows + own,
        l["total"].as_i64().unwrap(),
        "children plus own files must equal the directory total"
    );
}

/// A child deleted mid-window must not leave phantom bytes in its sparkline.
///
/// Same failure mode as the stacked area: the deleted path is absent from the
/// end-of-window snapshot, so an attribution walk that only consults that
/// snapshot drops its negative delta.
#[tokio::test]
async fn listing_sparkline_reflects_a_mid_window_deletion() {
    let mut f = Fixture::new();
    f.write("keep/a.bin", 2 << 20);
    f.write("keep/doomed/big.bin", 40 << 20);
    f.snapshot();
    f.snapshot();
    fs::remove_dir_all(f.root.join("keep/doomed")).unwrap();
    f.snapshot();
    f.snapshot();

    let (state, root) = f.finish();
    let l = get(&state, &format!("/api/v1/listing?path={}&from=-7d&points=8", enc(&root))).await;
    let keep = l["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "keep")
        .expect("keep should be listed");

    let spark: Vec<i64> = keep["spark"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    assert!(spark[0] >= 40 << 20, "should start large, got {}", spark[0]);
    assert!(
        *spark.last().unwrap() < 8 << 20,
        "the deletion never showed up in the trend: ends at {}",
        spark.last().unwrap()
    );
    assert_eq!(*spark.last().unwrap(), keep["size"].as_i64().unwrap());
    assert!(keep["delta"].as_i64().unwrap() <= -(40 << 20));
}

/// The Explorer's "go up" row navigates by a path the server resolved, not by
/// one the browser rebuilt from what it is displaying. That matters because a
/// filename that is not valid UTF-8 is *displayed* lossily: trimming the last
/// component off the string on screen produces a path that no longer resolves
/// to the directory it came from.
#[tokio::test]
async fn listing_reports_a_parent_to_navigate_back_to() {
    let mut f = Fixture::new();
    f.write("outer/inner/deep.bin", 6 << 20);
    f.write("outer/sibling.bin", 2 << 20);
    f.snapshot();
    let (state, root) = f.finish();

    // At the scan root there is nowhere further up to go.
    let top = get(&state, &format!("/api/v1/listing?path={}&from=-7d", enc(&root))).await;
    assert!(top["parent"].is_null(), "the root claimed a parent: {}", top["parent"]);

    // One level down, the parent is the root, addressed by its full path.
    let outer = format!("{}/outer", root.display());
    let l = get(&state, &format!("/api/v1/listing?path={}&from=-7d", enc(Path::new(&outer)))).await;
    assert_eq!(l["parent"]["path"]["name"].as_str().unwrap(), root.to_str().unwrap());

    // Two levels down, it is the intermediate directory — and the path it
    // hands back has to be one the API accepts, or the row is a dead end.
    let inner = format!("{}/outer/inner", root.display());
    let l = get(&state, &format!("/api/v1/listing?path={}&from=-7d", enc(Path::new(&inner)))).await;
    assert_eq!(l["parent"]["name"].as_str().unwrap(), "outer");
    assert_eq!(l["parent"]["path"]["name"].as_str().unwrap(), outer);

    let back = l["parent"]["path"]["name"].as_str().unwrap().to_string();
    let up = get(&state, &format!("/api/v1/listing?path={}&from=-7d", enc(Path::new(&back)))).await;
    assert_eq!(up["path"]["name"].as_str().unwrap(), outer);
    let names: Vec<&str> =
        up["rows"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"inner"), "walking up lost the child we came from: {names:?}");

    // The parent's own figures are reported, even though the row renders them
    // only in its tooltip.
    assert!(l["parent"]["size"].as_i64().unwrap() >= 8 << 20);
}

/// The snapshot cache must be bounded by memory, not by a count.
///
/// A count is the wrong unit: a snapshot of a 100k-entity root costs tens of
/// megabytes and one of a 2.3M-entity volume costs hundreds, so "keep eight"
/// is a modest cache on one machine and an OOM kill on another. Measured on a
/// 1.3M-entity fixture, holding eight would have needed some 1.8 GB against a
/// unit that caps the service at 1 GB.
#[tokio::test]
async fn the_snapshot_cache_is_bounded_and_reports_itself() {
    let mut f = Fixture::new();
    f.write("a/big.bin", 5 << 20);
    f.snapshot();
    for i in 0..6 {
        f.write(&format!("a/f{i}.bin"), (2 << 20) + i);
        f.snapshot();
    }
    let (state, root) = f.finish();

    // Visit every scan, which is what dragging the time slider does.
    let scans = get(&state, "/api/v1/scans").await;
    let ids: Vec<i64> =
        scans["scans"].as_array().unwrap().iter().map(|s| s["scan_id"].as_i64().unwrap()).collect();
    assert!(ids.len() >= 6, "fixture did not produce enough scans");
    for id in &ids {
        get(&state, &format!("/api/v1/tree?path={}&at=scan:{id}", enc(&root))).await;
    }

    let c = get(&state, "/api/v1/cache").await;
    let n = c["snapshots"].as_u64().unwrap();
    let bytes = c["bytes"].as_u64().unwrap();
    let budget = c["budget_bytes"].as_u64().unwrap();
    let max = c["max_snapshots"].as_u64().unwrap();

    assert!(n >= 1, "the cache emptied itself: {c}");
    assert!(n <= max, "count cap ignored: {c}");
    // One snapshot may exceed the budget on its own — evicting the one just
    // built would mean rebuilding it for the next request — but two must not.
    assert!(
        n == 1 || bytes <= budget,
        "cache is over budget with {n} snapshots: {c}"
    );
    assert!(bytes > 0, "a cached snapshot reported zero size: {c}");
}

/// The status line's facts have to be real ones.
///
/// A version number cannot tell you whether a deployed copy landed — it is
/// identical across every build between releases — so the page reports the
/// commit and the binary's own mtime too, and its own database size. All of
/// that has to survive being plumbed through the API.
#[tokio::test]
async fn health_reports_the_build_and_the_database_size() {
    fs::create_dir_all("target/fixtures").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("dutime-health-")
        .tempdir_in("target/fixtures")
        .unwrap();
    let db = dir.path().join("h.db");

    // A real file on disk, because the size is read with stat.
    {
        let store = Store::open(&db).unwrap();
        store.ensure_root(std::path::Path::new("/tmp")).unwrap();
    }
    let state = Arc::new(AppState::open(&db).unwrap());
    let h = get(&state, "/api/v1/health").await;

    assert_eq!(h["status"], "ok");
    assert_eq!(h["version"], env!("CARGO_PKG_VERSION"));
    // The build stamp is the version plus something that identifies the
    // build; the bare semver alone would defeat the point.
    let build = h["build"].as_str().expect("no build stamp");
    assert!(build.starts_with(env!("CARGO_PKG_VERSION")), "{build}");
    assert!(build.len() > env!("CARGO_PKG_VERSION").len() + 4, "stamp carries no commit: {build}");

    assert!(h["built_at"].is_string(), "no binary mtime: {h}");
    let size = h["db_bytes"].as_u64().expect("no db size");
    assert!(size > 0, "reported an empty database for a file that exists: {h}");
    assert_eq!(
        size,
        fs::metadata(&db).unwrap().len(),
        "reported size does not match the file on disk"
    );
    assert!(h["wal_bytes"].is_number(), "{h}");

    // The footer's source link comes from Cargo.toml, so there is one place
    // to change it rather than a URL copied into the JavaScript.
    assert_eq!(h["repository"], option_env!("CARGO_PKG_REPOSITORY").unwrap_or_default());
    assert!(
        h["repository"].as_str().is_some_and(|r| r.starts_with("https://")),
        "repository is not an absolute https URL: {h}"
    );
}

/// A directory that grew must be listed even when a thousand bigger ones did
/// not.
///
/// The listing can only show so many entries, and it used to choose them by
/// size. In a directory of thousands that hid exactly the wrong thing: a
/// small folder that doubled sat below every large folder that did nothing,
/// fell outside the limit, and was reported only as part of a count of
/// entries "not shown".
#[tokio::test]
async fn a_grower_beats_big_static_neighbours_for_a_listing_slot() {
    let mut f = Fixture::new();
    // Sixty large directories that never change...
    for i in 0..60 {
        f.write(&format!("static{i:03}/bulk.bin"), 8 << 20);
    }
    // ...and one small one that does.
    f.write("tiny/log.bin", 1 << 20);
    f.snapshot();
    f.write("tiny/log.bin", 6 << 20);
    f.snapshot();

    let (state, root) = f.finish();
    // Room for far fewer entries than there are directories.
    let l = get(
        &state,
        &format!("/api/v1/listing?path={}&from=-7d&limit=5", enc(&root)),
    )
    .await;

    let rows = l["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 5, "limit not honoured: {}", rows.len());
    let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"tiny"), "the only directory that grew was dropped: {names:?}");

    // It is picked for having moved, not for being big: every other entry
    // shown is larger than it.
    let tiny = rows.iter().find(|r| r["name"] == "tiny").unwrap();
    assert!(tiny["delta"].as_i64().unwrap() > 0, "{tiny}");
    assert!(
        rows.iter().filter(|r| r["name"] != "tiny").all(|r| {
            r["size"].as_i64().unwrap() > tiny["size"].as_i64().unwrap()
        }),
        "expected the rest of the slots to go to larger, static entries: {names:?}"
    );

    // And the hidden ones are reported as unchanged, which they are.
    assert!(l["truncated"].as_u64().unwrap() >= 55, "{l}");
    assert_eq!(
        l["truncated_changed"], serde_json::json!(0),
        "something that changed was hidden: {}", l["truncated_changed"]
    );
}

/// Selecting by movement must not corrupt the figures it selects on.
#[tokio::test]
async fn a_truncated_listing_still_reports_each_row_correctly() {
    let mut f = Fixture::new();
    for i in 0..20 {
        f.write(&format!("d{i:02}/f.bin"), (2 << 20) + (i << 10));
    }
    f.snapshot();
    for i in 0..6 {
        f.write(&format!("d{i:02}/f.bin"), (9 << 20) + (i << 10));
    }
    f.snapshot();

    let (state, root) = f.finish();
    let l = get(&state, &format!("/api/v1/listing?path={}&from=-7d&limit=8", enc(&root))).await;

    for r in l["rows"].as_array().unwrap() {
        let spark = r["spark"].as_array().unwrap();
        assert_eq!(
            spark.last().unwrap().as_i64().unwrap(),
            r["size"].as_i64().unwrap(),
            "sparkline for {} does not end at its size", r["name"]
        );
        assert_eq!(
            spark.first().unwrap().as_i64().unwrap(),
            r["before"].as_i64().unwrap(),
            "sparkline for {} does not start at its size then", r["name"]
        );
        assert_eq!(
            r["delta"].as_i64().unwrap(),
            r["size"].as_i64().unwrap() - r["before"].as_i64().unwrap()
        );
    }
    // Every one that moved got a slot, so the rest are unchanged.
    assert_eq!(l["truncated_changed"], serde_json::json!(0), "{l}");
}

/// The window control has to move the Overview chart, not just the table
/// beneath it.
///
/// The chart used to be built from the entire recorded history regardless,
/// so picking "Last hour" narrowed the gainers list while the graph above it
/// carried on showing everything — two cards on one page disagreeing about
/// what the window meant.
#[tokio::test]
async fn the_overview_chart_follows_the_window() {
    let mut f = Fixture::new();
    // Eight hourly samples; the fixture clock advances an hour per snapshot.
    for i in 0..8 {
        f.write("data/f.bin", (4 << 20) + (i << 20));
        f.snapshot();
    }
    let (state, _root) = f.finish();

    let all = get(&state, "/api/v1/overview").await;
    let wide = get(&state, "/api/v1/overview?from=-30d").await;
    let narrow = get(&state, "/api/v1/overview?from=-3h").await;

    let n = |v: &Value| v["history"].as_array().unwrap().len();
    assert_eq!(n(&all), n(&wide), "an ample window should show everything");
    assert!(n(&all) >= 8, "fixture produced too few samples: {}", n(&all));
    assert!(
        n(&narrow) < n(&all),
        "the window did not cut the chart: {} of {}",
        n(&narrow),
        n(&all)
    );
    assert!(n(&narrow) >= 1, "the window cut everything: {narrow}");

    // Every sample shown must fall inside the window.
    let from = narrow["window_from"].as_i64().expect("window start not reported");
    for p in narrow["history"].as_array().unwrap() {
        let t = p[0].as_i64().unwrap();
        assert!(t >= from, "sample at {t} predates the window start {from}");
    }

    // The tracked-size tile is the size *now* and must not move with the
    // window — it used to be read off the end of the series, which a narrow
    // window can empty.
    assert_eq!(all["total"], narrow["total"], "tracked size moved with the window");
    assert!(all["total"].as_i64().unwrap() > 0);

    // Nor may the projection: it is a property of the disk, not of the view,
    // and it is fitted to every sample regardless of what is on screen.
    assert_eq!(
        all["forecast"], narrow["forecast"],
        "the projection changed with the view control"
    );
}

/// A file created and deleted inside the window still gets a row.
///
/// This is the case that sends people looking: a directory's trend spikes and
/// returns to baseline, and nothing inside it shows the same shape — because
/// the thing that caused it is no longer there to be listed. Its net change
/// over the window is zero, so it cannot be found by ranking on change
/// either; the peak is the only number that describes it.
#[tokio::test]
async fn a_file_created_and_deleted_inside_the_window_is_listed() {
    let mut f = Fixture::new();
    f.write("cfg/app.db", 2 << 20);
    f.snapshot();
    f.write("cfg/app.db-wal", 200 << 20); // the spike
    f.snapshot();
    fs::remove_file(f.root.join("cfg/app.db-wal")).unwrap(); // checkpointed away
    f.snapshot();
    f.write("cfg/app.db-wal", 1 << 20); // recreated small
    f.snapshot();

    let (state, root) = f.finish();
    let cfg = format!("{}/cfg", root.display());
    let l = get(
        &state,
        &format!("/api/v1/listing?path={}&from=-7d&points=8", enc(Path::new(&cfg))),
    )
    .await;
    let rows = l["rows"].as_array().unwrap();

    // One row for the name, not one per generation. The store records a new
    // path each time the file is recreated — a refilled location is not the
    // same bytes — but the listing is about locations, and a WAL checkpointed
    // away daily would otherwise bury the directory in its own history.
    let wal: Vec<&Value> = rows.iter().filter(|r| r["name"] == "app.db-wal").collect();
    assert_eq!(wal.len(), 1, "one row per location, got {}: {rows:#?}", wal.len());
    let w = wal[0];
    assert_eq!(w["generations"], serde_json::json!(2), "generations not reported: {w}");

    // Something is there now, so the row is not struck through, and it
    // carries the current file's size.
    assert!(w["gone"].is_null(), "a location that exists was marked gone: {w}");
    assert_eq!(w["size"], serde_json::json!(1 << 20));

    // The trend is the location's whole story: the spike, the gap at zero
    // while nothing was there, and the small file that replaced it.
    let spark: Vec<i64> =
        w["spark"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect();
    assert!(spark.iter().max().unwrap() >= &(200 << 20), "trend lost the spike: {spark:?}");
    assert!(spark.contains(&0), "trend never dips to zero for the gap: {spark:?}");
    assert_eq!(*spark.last().unwrap(), 1 << 20, "trend must end at the current size");
}

/// A deleted directory reports no counts, and that absence is the contract.
///
/// Counts come from the resident tree, so an entry that is gone has none,
/// and sending zero would read as "it was empty" rather than "it is not
/// there any more". The omission is deliberate — but it means `kind` alone
/// does not imply the fields are present, because a deleted directory is
/// still a directory. The web UI read them straight off any `dir` row to
/// build a tooltip, so one removed directory threw and took the entire
/// Explorer tab down with it: no listing, no composition chart, just an
/// error. Pin the shape here so the omission stays visible to whoever
/// renders it next.
#[tokio::test]
async fn a_deleted_directory_reports_no_counts() {
    let mut f = Fixture::new();
    f.write("keep/a.bin", 3 << 20);
    f.write("goingaway/sub/b.bin", 5 << 20);
    f.snapshot();
    fs::remove_dir_all(f.root.join("goingaway")).unwrap();
    f.snapshot();

    let (state, root) = f.finish();
    let l = get(&state, &format!("/api/v1/listing?path={}&from=-7d&points=8", enc(&root))).await;
    let rows = l["rows"].as_array().unwrap();

    let gone =
        rows.iter().find(|r| r["name"] == "goingaway").expect("a deleted directory is still listed");
    assert_eq!(gone["gone"], serde_json::json!(true), "not flagged as deleted: {gone}");
    assert_eq!(gone["kind"], serde_json::json!("dir"), "still a directory: {gone}");
    assert!(gone["dirs"].is_null(), "a deleted entry must not report counts: {gone}");
    assert!(gone["files"].is_null(), "a deleted entry must not report counts: {gone}");

    // The surviving sibling does carry them, so a missing count means "gone"
    // and not merely a field this endpoint never sends.
    let live =
        rows.iter().find(|r| r["name"] == "keep").expect("the surviving directory is listed");
    assert!(live["dirs"].is_i64(), "a live directory must report counts: {live}");
    assert!(live["files"].is_i64(), "a live directory must report counts: {live}");
}

/// A diff must not draw the parts of the tree that did not change.
///
/// A media library is almost entirely static between two scans: a seven-day
/// diff of one returned 41,620 rectangles of which 41,486 had a delta of
/// exactly zero, so the hundred that had moved were invisible among them and
/// the response was 7.5 MB. A subtree with no movement anywhere inside it
/// carries no diff information at all, by definition, so it is drawn as one
/// tile at its own size instead of being opened up.
#[tokio::test]
async fn a_diff_collapses_subtrees_where_nothing_moved() {
    let mut f = Fixture::new();
    // Two shows that never change, with enough depth to bury anything.
    for show in ["quiet_a", "quiet_b"] {
        for season in ["s1", "s2"] {
            for ep in ["e1", "e2", "e3"] {
                f.write(&format!("tv/{show}/{season}/{ep}.mkv"), 2 << 20);
            }
        }
    }
    // One show that does.
    for season in ["s1", "s2"] {
        for ep in ["e1", "e2", "e3"] {
            f.write(&format!("tv/loud/{season}/{ep}.mkv"), 2 << 20);
        }
    }
    f.snapshot();
    f.write("tv/loud/s2/e3.mkv", 40 << 20); // the only movement in the tree
    f.snapshot();

    let (state, root) = f.finish();
    let scans = get(&state, "/api/v1/scans?limit=100").await;
    let ids: Vec<i64> =
        scans["scans"].as_array().unwrap().iter().map(|s| s["scan_id"].as_i64().unwrap()).collect();
    let (s1, s2) = (ids[0], ids[ids.len() - 1]);
    let d = get(
        &state,
        &format!(
            "/api/v1/diff?path={}&from=scan:{s1}&to=scan:{s2}&depth=6&limit=300",
            enc(&root)
        ),
    )
    .await;

    fn find<'a>(n: &'a Value, name: &str) -> Option<&'a Value> {
        if n["name"] == name {
            return Some(n);
        }
        n["children"].as_array()?.iter().find_map(|c| find(c, name))
    }
    fn count(n: &Value) -> usize {
        1 + n["children"].as_array().map_or(0, |cs| cs.iter().map(count).sum())
    }

    let node = &d["node"];

    // The show that changed is opened all the way down to the file, because
    // naming the file is the entire point of the view.
    let loud = find(node, "loud").expect("the show that changed is missing");
    assert!(
        find(loud, "e3.mkv").is_some(),
        "the diff stopped short of the file that moved: {loud:#}"
    );

    // The shows that did not change are single tiles, still carrying their
    // size, and saying that detail was withheld rather than looking empty.
    for quiet in ["quiet_a", "quiet_b"] {
        let q = find(node, quiet).unwrap_or_else(|| panic!("{quiet} vanished from the diff"));
        assert!(q["children"].is_null(), "{quiet} did not change but was opened up: {q:#}");
        assert!(q["collapsed"].is_i64(), "{quiet} was collapsed without saying so: {q:#}");
        assert!(q["value"].as_i64().unwrap() > 0, "{quiet} lost its area: {q:#}");
    }

    // Twelve static episodes across two shows are not drawn at all.
    assert!(
        count(node) < 14,
        "the diff still draws the static half of the tree: {} tiles",
        count(node)
    );
}

/// The change must survive truncation, even when it is the smallest thing.
///
/// Children were ranked by size alone and cut at `limit`, so a directory
/// whose largest children are all static hid its movement behind them. On a
/// real library `Movies` had moved 48 GB while its 300 largest children had
/// moved nothing between them — the answer was off the end of the list. Once
/// unmoved subtrees collapse, that becomes an outright false statement: a
/// tile reporting "nothing inside here moved" on the strength of a look that
/// never reached the thing that did.
#[tokio::test]
async fn a_small_change_outranks_large_static_siblings() {
    let mut f = Fixture::new();
    // More static children than the diff will draw, every one of them larger
    // than the thing that actually moves.
    for i in 0..60 {
        f.write(&format!("movies/big{i:03}/feature.mkv"), 8 << 20);
    }
    f.write("movies/little/clip.mkv", 1 << 20);
    f.snapshot();
    f.write("movies/little/clip.mkv", 3 << 20); // the only movement
    f.snapshot();

    let (state, root) = f.finish();
    let scans = get(&state, "/api/v1/scans?limit=100").await;
    let ids: Vec<i64> =
        scans["scans"].as_array().unwrap().iter().map(|s| s["scan_id"].as_i64().unwrap()).collect();
    let (s1, s2) = (ids[0], ids[ids.len() - 1]);

    // A limit far below the number of siblings, so ranking is what decides.
    let d = get(
        &state,
        &format!(
            "/api/v1/diff?path={}&from=scan:{s1}&to=scan:{s2}&depth=6&limit=10",
            enc(&root)
        ),
    )
    .await;

    fn find<'a>(n: &'a Value, name: &str) -> Option<&'a Value> {
        if n["name"] == name {
            return Some(n);
        }
        n["children"].as_array()?.iter().find_map(|c| find(c, name))
    }

    let movies = find(&d["node"], "movies").expect("movies is missing");
    assert!(
        movies["children"].is_array(),
        "the directory that moved was collapsed as static: {movies:#}"
    );
    let little = find(movies, "little")
        .expect("the one child that moved was cut in favour of larger static siblings");
    assert_eq!(little["delta"], serde_json::json!(2 << 20));
}

/// Something deleted before the window began must not reappear.
#[tokio::test]
async fn a_deletion_outside_the_window_is_not_listed() {
    let mut f = Fixture::new();
    f.write("cfg/old.bin", 40 << 20);
    f.snapshot();
    fs::remove_file(f.root.join("cfg/old.bin")).unwrap();
    f.snapshot();
    // Several scans later, so a short window cannot reach the deletion.
    for i in 0..4 {
        f.write(&format!("cfg/keep{i}.bin"), 2 << 20);
        f.snapshot();
    }

    let (state, root) = f.finish();
    let cfg = format!("{}/cfg", root.display());
    let recent = get(
        &state,
        &format!("/api/v1/listing?path={}&from=-2h", enc(Path::new(&cfg))),
    )
    .await;
    assert!(
        recent["rows"].as_array().unwrap().iter().all(|r| r["gone"].is_null()),
        "a deletion from before the window was listed: {}", recent["rows"]
    );

    // A window that does reach back does show it.
    let wide = get(
        &state,
        &format!("/api/v1/listing?path={}&from=-7d", enc(Path::new(&cfg))),
    )
    .await;
    let gone: Vec<&Value> =
        wide["rows"].as_array().unwrap().iter().filter(|r| r["gone"] == serde_json::json!(true)).collect();
    assert_eq!(gone.len(), 1, "the in-window deletion is missing: {}", wide["rows"]);
    assert_eq!(gone[0]["name"], "old.bin");
    // It existed when the window opened, so it shows as a real loss.
    assert!(gone[0]["delta"].as_i64().unwrap() <= -(40 << 20), "{}", gone[0]);
}

/// The Overview has to carry enough for the page to warn before anyone reads
/// a number off it: how old the newest scan is, what cadence to judge that
/// against, and whether the filesystem holding the database has room to
/// record the next one.
///
/// The fixture's clock advances an hour per snapshot, so its scans look like
/// an hourly root that stopped several hours ago — which is exactly the shape
/// the banner exists for.
#[tokio::test]
async fn the_overview_reports_how_fresh_it_is() {
    let mut f = Fixture::new();
    for i in 0..6 {
        f.write("data/f.bin", (4 << 20) + (i << 20));
        f.snapshot();
    }
    let (state, _root) = f.finish();

    let o = get(&state, "/api/v1/overview").await;
    let fr = &o["freshness"];

    // No scheduler owns this root in a test, so the cadence has to come from
    // the scans themselves — the same path a cron-driven deployment takes.
    assert_eq!(fr["known"], serde_json::json!(true), "{o}");
    assert_eq!(fr["interval_source"], serde_json::json!("observed"), "{fr}");
    assert_eq!(fr["interval_s"], serde_json::json!(3600), "{fr}");
    assert!(fr["stale"].as_bool().unwrap(), "hours-old fixture scans should read as stale: {fr}");
    assert!(fr["age_s"].as_i64().unwrap() > 3600, "{fr}");
    assert_eq!(fr["consecutive_failures"], serde_json::json!(0), "{fr}");

    // Free space where the database lives, which the page needs to tell
    // "duTime cannot write" apart from "nothing has changed".
    let db = &o["db"];
    assert!(db["free_bytes"].is_i64() || db["free_bytes"].is_null(), "{db}");
}
