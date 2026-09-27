//! The **unified mirror**: one non-shallow mirror per repo holds the
//! branch tips, retained WIP artifacts that never reached origin, and the
//! `refs/retained/merged/<sha>` ledger, so a clone can be allocated at any
//! of them, and a sha the pool does not hold is classified `NotHeld`
//! rather than surfacing as a raw `bad object`.
//!
//! These tests exercise the `init` / `record_merged` / retain-namespace /
//! `reachable` surface.

mod common;

use std::path::Path;
use std::process::Command;

use clone_pool::{Pool, Reachable, Sha};

/// Run git in `dir`, asserting success; returns trimmed stdout.
fn git(dir: &Path, args: &[&str]) -> String {
    common::git(dir, args)
}

/// Run `git show --quiet <sha>` in `dir`; return whether it succeeded
/// (i.e. the object is present and parseable in that repo's ODB).
fn can_show(dir: &Path, sha: &Sha) -> bool {
    Command::new("git")
        .args(["show", "--quiet", "--oneline", sha.as_str()])
        .current_dir(dir)
        .output()
        .expect("spawn git show")
        .status
        .success()
}

/// Build a bare upstream with a couple of commits on `main`, plus a
/// working clone to author further commits in. Returns
/// `(tmp, upstream_path, work_path, main_tip_sha)`.
fn upstream_with_main() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    Sha,
) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path().to_path_buf();
    let upstream = base.join("upstream.git");
    let work = base.join("work");

    git(
        &base,
        &["init", "--bare", "-b", "main", upstream.to_str().unwrap()],
    );
    git(
        &base,
        &["clone", upstream.to_str().unwrap(), work.to_str().unwrap()],
    );
    std::fs::write(work.join("README"), "unified fixture\n").unwrap();
    common::add_and_commit(&work, "c0: initial");
    std::fs::write(work.join("file0"), "0\n").unwrap();
    let tip = common::add_and_commit(&work, "c1: main tip");
    git(&work, &["push", "origin", "main"]);

    (tmp, upstream, work, Sha::new(tip))
}

/// The core gate: a clone can be allocated at the branch tip, at a
/// retained WIP artifact that never reached origin, and at a merged-ledger
/// sha, all served from the one mirror.
#[test]
fn a_clone_can_be_allocated_at_the_tip_a_retained_artifact_and_a_merged_sha() {
    let (_tmp, upstream, work, main_tip) = upstream_with_main();
    let pool_dir = upstream.parent().unwrap().join("pool");
    let pool = Pool::open(&pool_dir);
    let repo = pool.repo("alpha");

    // One non-shallow bare mirror.
    repo.init(upstream.to_str().unwrap(), Some("main"))
        .expect("init");

    // 1) A retained WIP artifact: author a commit in an allocated slot
    //    and retain it WITHOUT pushing to origin, so it lives only in the
    //    pool — exactly the AskManager-yield case.
    let slot = pool_dir.join("alpha-slot");
    let clone = repo
        .allocate(&slot, main_tip.as_str())
        .expect("allocate from mirror");
    std::fs::write(slot.join("wip.txt"), "work in progress\n").unwrap();
    let wip_sha = Sha::new(common::add_and_commit(&slot, "wip: implementer artifact"));
    repo.retain_commits(&clone, "alpha-proj/pr-1", std::slice::from_ref(&wip_sha))
        .expect("retain wip");

    // 2) A merged-ledger sha that the pool has NOT seen yet: advance
    //    origin/main (as a merge would) and record it. record_merged must
    //    fetch-if-absent (G4) before writing the ledger ref.
    std::fs::write(work.join("file1"), "1\n").unwrap();
    let merged_sha = Sha::new(common::add_and_commit(&work, "c2: merged result"));
    git(&work, &["push", "origin", "main"]);
    repo.record_merged(&merged_sha)
        .expect("record_merged with fetch-if-absent");

    // The durable ledger ref exists in the mirror.
    let mirror = repo.source_path();
    let ledger = git(
        &mirror,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/retained/merged/{merged_sha}"),
        ],
    );
    assert_eq!(
        ledger,
        merged_sha.as_str(),
        "merged ledger ref points at the sha"
    );

    // 3) A clone at each class of commit, served from the mirror.
    for (name, sha) in [
        ("tip", &main_tip),
        ("wip", &wip_sha),
        ("merged", &merged_sha),
    ] {
        let dest = pool_dir.join(format!("alpha-at-{name}"));
        repo.allocate(&dest, sha.as_str())
            .unwrap_or_else(|e| panic!("allocate at the {name} sha: {e}"));
        assert_eq!(
            git(&dest, &["rev-parse", "HEAD"]),
            sha.as_str(),
            "a clone allocated at the {name} sha checks it out"
        );
    }

    // 4) Typed reachability gate (G10).
    assert_eq!(repo.reachable(&wip_sha).unwrap(), Reachable::Held);
    assert_eq!(repo.reachable(&merged_sha).unwrap(), Reachable::Held);
    let absent = Sha::new("1234567890123456789012345678901234567890");
    assert_eq!(
        repo.reachable(&absent).unwrap(),
        Reachable::NotHeld,
        "a sha the pool does not hold is NotHeld, not a transport error"
    );
    assert!(
        !can_show(&mirror, &absent),
        "absent sha genuinely not showable"
    );
}

/// record_merged is idempotent (G3: replay-safe) and the merged ledger
/// survives a teardown drop of the producing job's WIP namespace.
#[test]
fn merged_ledger_is_idempotent_and_survives_namespace_drop() {
    let (_tmp, upstream, work, main_tip) = upstream_with_main();
    let pool_dir = upstream.parent().unwrap().join("pool");
    let repo = Pool::open(&pool_dir).repo("alpha");
    repo.init(upstream.to_str().unwrap(), Some("main")).unwrap();

    // Retain a WIP artifact under a job namespace.
    let slot = pool_dir.join("alpha-slot");
    let clone = repo.allocate(&slot, main_tip.as_str()).unwrap();
    std::fs::write(slot.join("wip.txt"), "wip\n").unwrap();
    let wip_sha = Sha::new(common::add_and_commit(&slot, "wip"));
    repo.retain_commits(&clone, "alpha-proj/pr-7", std::slice::from_ref(&wip_sha))
        .unwrap();

    // Merge result, recorded twice (idempotent).
    std::fs::write(work.join("file1"), "1\n").unwrap();
    let merged_sha = Sha::new(common::add_and_commit(&work, "merged"));
    git(&work, &["push", "origin", "main"]);
    repo.record_merged(&merged_sha).unwrap();
    repo.record_merged(&merged_sha)
        .expect("second record_merged is a no-op");

    // Teardown drops the WIP namespace; the merged ledger must persist.
    repo.drop_retained("alpha-proj/pr-7").unwrap();

    let mirror = repo.source_path();
    assert!(
        Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                &format!("refs/retained/merged/{merged_sha}")
            ])
            .current_dir(&mirror)
            .output()
            .unwrap()
            .status
            .success(),
        "merged ledger ref survives the job-namespace drop"
    );
    assert_eq!(repo.reachable(&merged_sha).unwrap(), Reachable::Held);

    // And a clone can still be allocated at the merged sha after teardown.
    let dest = pool_dir.join("alpha-at-merged");
    repo.allocate(&dest, merged_sha.as_str()).unwrap();
    assert_eq!(git(&dest, &["rev-parse", "HEAD"]), merged_sha.as_str());
}

/// record_merged fails loudly (not a dangling ref) when the sha is
/// neither in the pool nor fetchable from origin.
#[test]
fn record_merged_errors_loudly_when_sha_unfetchable() {
    let (_tmp, upstream, _work, _main_tip) = upstream_with_main();
    let pool_dir = upstream.parent().unwrap().join("pool");
    let repo = Pool::open(&pool_dir).repo("alpha");
    repo.init(upstream.to_str().unwrap(), Some("main")).unwrap();

    let bogus = Sha::new("1234567890123456789012345678901234567890");
    let err = repo.record_merged(&bogus);
    assert!(
        err.is_err(),
        "unfetchable merged sha must fail, not write a dangling ledger ref"
    );

    // No ledger ref was written.
    let mirror = repo.source_path();
    assert!(
        !Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                &format!("refs/retained/merged/{bogus}")
            ])
            .current_dir(&mirror)
            .output()
            .unwrap()
            .status
            .success(),
        "no ledger ref for an unrecorded sha"
    );
}

/// G5 — a dependent's `retain_borrowed` anchor on a base a sibling
/// produced survives the producer's teardown drop. `retain_borrowed`
/// creates the dependent's own ref even though `retain_commits` would
/// have skipped the already-present object.
#[test]
fn retain_borrowed_anchors_base_across_producer_teardown() {
    let (_tmp, upstream, _work, main_tip) = upstream_with_main();
    let pool_dir = upstream.parent().unwrap().join("pool");
    let repo = Pool::open(&pool_dir).repo("alpha");
    repo.init(upstream.to_str().unwrap(), Some("main")).unwrap();

    // Producer authors an in-flight base and retains it under its own ns.
    let slot = pool_dir.join("alpha-slot");
    let clone = repo.allocate(&slot, main_tip.as_str()).unwrap();
    std::fs::write(slot.join("base.txt"), "stacked base\n").unwrap();
    let base = Sha::new(common::add_and_commit(&slot, "producer: topic-branch base"));
    repo.retain_commits(&clone, "alpha-proj/pr-1", std::slice::from_ref(&base))
        .unwrap();

    // Dependent anchors the SAME base under its own ns. retain_commits
    // would skip it (already present); retain_borrowed must still create
    // the dependent's ref.
    assert!(
        repo.retain_borrowed("alpha-proj/pr-2", &base).unwrap(),
        "retain_borrowed anchors an already-present base"
    );

    // Producer tears down, dropping ITS namespace.
    repo.drop_retained("alpha-proj/pr-1").unwrap();

    // The dependent's ref and the base object both survive.
    let mirror = repo.source_path();
    assert_eq!(
        git(
            &mirror,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/retained/wip/alpha-proj,/pr-2,/{base}")
            ]
        ),
        base.as_str(),
        "dependent's borrowed-base ref survives the producer drop"
    );
    assert_eq!(repo.reachable(&base).unwrap(), Reachable::Held);

    // Anchoring a sha the pool does not hold is a precondition violation.
    let absent = Sha::new("1234567890123456789012345678901234567890");
    assert!(!repo.retain_borrowed("alpha-proj/pr-2", &absent).unwrap());
}

/// Finding 1 — `reachable()` reflects durable *ref-reachability*, not bare
/// object presence. A retained WIP artifact reads `Held` while a namespace
/// anchors it, and `NotHeld` once the last ref is dropped — even though the
/// loose object may linger until GC. (A presence-only probe would wrongly
/// keep reporting `Held`, so a manager could treat prunable work as durable.)
#[test]
fn reachable_tracks_ref_anchoring_not_object_presence() {
    let (_tmp, upstream, _work, main_tip) = upstream_with_main();
    let pool_dir = upstream.parent().unwrap().join("pool");
    let repo = Pool::open(&pool_dir).repo("alpha");
    repo.init(upstream.to_str().unwrap(), Some("main")).unwrap();

    // A WIP artifact (child of the tip, reachable from no branch) retained
    // under a single job namespace.
    let slot = pool_dir.join("alpha-slot");
    let clone = repo.allocate(&slot, main_tip.as_str()).unwrap();
    std::fs::write(slot.join("wip.txt"), "wip\n").unwrap();
    let wip_sha = Sha::new(common::add_and_commit(
        &slot,
        "wip: only-namespace-anchored",
    ));
    repo.retain_commits(&clone, "alpha-proj/pr-9", std::slice::from_ref(&wip_sha))
        .unwrap();

    // Anchored by its namespace ref → Held.
    assert_eq!(repo.reachable(&wip_sha).unwrap(), Reachable::Held);

    // Drop the only namespace that anchors it. gc.auto=0, so the loose
    // object survives — but no ref reaches it any longer.
    repo.drop_retained("alpha-proj/pr-9").unwrap();
    let mirror = repo.source_path();
    let object_still_present = Command::new("git")
        .args(["cat-file", "-e", wip_sha.as_str()])
        .current_dir(&mirror)
        .output()
        .unwrap()
        .status
        .success();

    // Presence-only would still say Held; ref-reachability says NotHeld.
    assert_eq!(
        repo.reachable(&wip_sha).unwrap(),
        Reachable::NotHeld,
        "a sha anchored by no ref is NotHeld even when its loose object lingers \
         (object_still_present={object_still_present})"
    );
}

/// A caller namespace that names the ledger prefix (`merged/<sha>`) encodes
/// under `refs/retained/wip/`, so it can never collide with the durable
/// ledger entry at `refs/retained/merged/<sha>` for that same sha.
#[test]
fn a_nested_namespace_cannot_collide_with_the_merged_ledger() {
    let (_tmp_up, upstream, _work, _main_tip) = upstream_with_main();
    let up = upstream.to_str().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    let base = repo.init(up, Some("main")).unwrap();

    // A namespace that names the ledger prefix and a sha under it must
    // coexist with that sha's own ledger entry.
    let ns = format!("merged/{}", base.as_str());
    repo.record_merged(&base).unwrap();
    assert!(
        repo.retain_borrowed(&ns, &base).unwrap(),
        "the caller ref is created, not refused"
    );
    repo.record_merged(&base).unwrap();
    assert!(
        repo.retain_reachable_in_namespace(&ns, &base).unwrap(),
        "the caller's ref exists beside the ledger entry"
    );
    let ledger = Command::new("git")
        .args([
            "rev-parse",
            "--verify",
            &format!("refs/retained/merged/{}", base.as_str()),
        ])
        .current_dir(repo.source_path())
        .output()
        .unwrap();
    assert!(
        ledger.status.success(),
        "the ledger entry is intact: {ledger:?}"
    );
}

/// `drop_retained` removes a namespace's whole subtree — its own refs and
/// every namespace nested beneath it — and nothing else: not its parent,
/// not a sibling, not a namespace whose name merely starts with the same
/// characters (`job` vs `jobs`), and not a same-named component elsewhere
/// in the tree (`other/job`).
#[test]
fn dropping_a_namespace_removes_its_subtree_and_nothing_else() {
    let (_tmp_up, upstream, _work, _main_tip) = upstream_with_main();
    let up = upstream.to_str().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    let base = repo.init(up, Some("main")).unwrap();
    let all = [
        "proj",
        "proj/job",
        "proj/job/a",
        "proj/job/a/b",
        "proj/jobs",
        "proj/sibling",
        "other/job",
    ];
    for ns in all {
        assert!(repo.retain_borrowed(ns, &base).unwrap(), "{ns} anchored");
    }
    let held = |ns: &str| repo.retain_reachable_in_namespace(ns, &base).unwrap();

    // Dropping a leaf-level namespace leaves its parent and siblings.
    repo.drop_retained("proj/job/a").unwrap();
    for ns in ["proj/job/a", "proj/job/a/b"] {
        assert!(!held(ns), "{ns} dropped with its subtree");
    }
    for ns in ["proj", "proj/job", "proj/jobs", "proj/sibling", "other/job"] {
        assert!(held(ns), "{ns} survives dropping proj/job/a");
    }

    // Dropping `proj/job` spares `proj/jobs`, whose name only shares a
    // prefix, and the parent and sibling.
    repo.drop_retained("proj/job").unwrap();
    assert!(!held("proj/job"), "proj/job dropped");
    for ns in ["proj", "proj/jobs", "proj/sibling", "other/job"] {
        assert!(held(ns), "{ns} survives dropping proj/job");
    }

    // Dropping a top-level namespace takes everything beneath it.
    repo.drop_retained("proj").unwrap();
    for ns in ["proj", "proj/job", "proj/jobs", "proj/sibling"] {
        assert!(!held(ns), "{ns} dropped with proj's subtree");
    }
    assert!(
        held("other/job"),
        "a same-named component elsewhere survives"
    );
}

/// `drop_retained` deletes every ref under a namespace in one transaction:
/// if any deletion is blocked, the whole batch fails and no ref in the
/// namespace is removed, rather than half-deleting.
#[test]
fn dropping_a_namespace_reports_failure_instead_of_half_deleting() {
    let (_tmp_up, upstream, _work, _main_tip) = upstream_with_main();
    let up = upstream.to_str().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    let base = repo.init(up, Some("main")).unwrap();
    repo.retain_borrowed("job/a", &base).unwrap();
    repo.retain_borrowed("job/b", &base).unwrap();

    // Block one ref's deletion; the drop must fail and keep both.
    let mirror = repo.source_path();
    let blocked = mirror.join(format!("refs/retained/wip/job,/b,/{}.lock", base.as_str()));
    std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    std::fs::write(&blocked, b"").unwrap();

    let err = repo.drop_retained("job").unwrap_err();
    assert!(format!("{err}").contains("none were removed"), "{err}");
    std::fs::remove_file(&blocked).unwrap();
    for ns in ["job/a", "job/b"] {
        assert!(
            repo.retain_reachable_in_namespace(ns, &base).unwrap(),
            "{ns} survives the failed drop"
        );
    }
}

/// Retaining from a caller's shallow clone must not hand the mirror a
/// shallow boundary: the mirror stays complete, and the retained commit's
/// full ancestry stays walkable in it.
///
/// The shallow boundary commit here (`c2`) is pushed to the upstream
/// *after* the pool mirror is initialized, so the mirror does not already
/// hold it — reproducing the case where a shallow source's boundary is
/// genuinely unknown to the mirror. `file://` forces git to honor
/// `--depth` for a same-filesystem clone; a plain local path clone
/// ignores it and would not actually be shallow.
#[test]
fn retaining_from_a_shallow_clone_leaves_the_mirror_complete() {
    let (_tmp_up, upstream, work, _main_tip) = upstream_with_main();
    let up = upstream.to_str().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    repo.init(up, Some("main")).unwrap();

    // Advance upstream past what the mirror has already fetched.
    std::fs::write(work.join("file2"), "2\n").unwrap();
    common::add_and_commit(&work, "c2: past mirror init");
    git(&work, &["push", "origin", "main"]);

    // A caller's shallow clone whose boundary (c2) the mirror has not seen.
    let shallow = tmp.path().join("shallow");
    let clone_out = Command::new("git")
        .args(["clone", "--depth", "1", &format!("file://{up}")])
        .arg(&shallow)
        .output()
        .unwrap();
    assert!(clone_out.status.success(), "{clone_out:?}");
    assert!(
        shallow.join(".git/shallow").exists(),
        "fixture must actually be shallow"
    );
    std::fs::write(shallow.join("f"), "x").unwrap();
    let sha = Sha::new(common::add_and_commit(&shallow, "wip"));

    let clone =
        clone_pool::testing::allocated_clone_for_tests(shallow.clone(), repo.root().to_path_buf());
    repo.retain_commits(&clone, "job", std::slice::from_ref(&sha))
        .unwrap();

    // The mirror must not have become shallow, and the retained commit's
    // ancestry must be walkable in it.
    let mirror = repo.source_path();
    assert!(
        !mirror.join("shallow").exists(),
        "mirror must stay complete"
    );
    let walk = Command::new("git")
        .args(["rev-list", "--count", sha.as_str()])
        .current_dir(&mirror)
        .output()
        .unwrap();
    assert!(walk.status.success(), "ancestry walkable: {walk:?}");
    let count: u32 = String::from_utf8_lossy(&walk.stdout)
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        count, 4,
        "expected exactly the full ancestry (c0, c1, c2, wip), got {count} commit(s)"
    );
}

/// Deepening a shallow source only completes it when the source's own
/// `origin` is complete. Here the caller's clone is shallow against an
/// origin that is itself shallow, so `fetch --unshallow` succeeds yet leaves
/// the clone missing `c2`, a commit the mirror has never seen either.
/// `retain_commits` must refuse rather than import a history the mirror
/// cannot walk: no ref, and no object, for the sha.
#[test]
fn retaining_from_a_clone_whose_origin_is_also_shallow_fails_loudly() {
    let (_tmp_up, upstream, work, _main_tip) = upstream_with_main();
    let up = upstream.to_str().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    repo.init(up, Some("main")).unwrap();

    // Upstream moves two commits past the mirror: c2 exists only upstream.
    std::fs::write(work.join("file2"), "2\n").unwrap();
    common::add_and_commit(&work, "c2: past mirror init");
    std::fs::write(work.join("file3"), "3\n").unwrap();
    common::add_and_commit(&work, "c3: past mirror init");
    git(&work, &["push", "origin", "main"]);

    // A shallow middle repo (holding only c3), and the caller's clone,
    // shallow against it.
    let middle = tmp.path().join("middle");
    let caller = tmp.path().join("caller");
    for (src, dest) in [
        (format!("file://{up}"), &middle),
        (format!("file://{}", middle.display()), &caller),
    ] {
        let out = Command::new("git")
            .args(["clone", "--depth", "1", &src])
            .arg(dest)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            dest.join(".git/shallow").exists(),
            "fixture must be shallow"
        );
    }
    std::fs::write(caller.join("f"), "x").unwrap();
    let sha = Sha::new(common::add_and_commit(&caller, "wip"));

    let clone =
        clone_pool::testing::allocated_clone_for_tests(caller.clone(), repo.root().to_path_buf());
    let err = repo
        .retain_commits(&clone, "job", std::slice::from_ref(&sha))
        .expect_err("a source that stays shallow after deepening must be refused");
    assert!(format!("{err}").contains("shallow"), "{err}");

    assert_eq!(repo.reachable(&sha).unwrap(), Reachable::NotHeld);
    let obj_check = Command::new("git")
        .args(["cat-file", "-e", sha.as_str()])
        .current_dir(repo.source_path())
        .output()
        .unwrap();
    assert!(
        !obj_check.status.success(),
        "no object must be imported for a refused import"
    );
}

/// A shallow source that cannot be deepened (no reachable `origin`) must
/// fail `retain_commits` loudly rather than importing a partial history:
/// the mirror gains no ref and no object for the sha.
#[test]
fn retaining_from_an_undeepenable_shallow_clone_fails_loudly() {
    let (_tmp_up, upstream, work, _main_tip) = upstream_with_main();
    let up = upstream.to_str().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    repo.init(up, Some("main")).unwrap();

    std::fs::write(work.join("file2"), "2\n").unwrap();
    common::add_and_commit(&work, "c2: past mirror init");
    git(&work, &["push", "origin", "main"]);

    let shallow = tmp.path().join("shallow");
    let clone_out = Command::new("git")
        .args(["clone", "--depth", "1", &format!("file://{up}")])
        .arg(&shallow)
        .output()
        .unwrap();
    assert!(clone_out.status.success(), "{clone_out:?}");
    assert!(
        shallow.join(".git/shallow").exists(),
        "fixture must actually be shallow"
    );
    std::fs::write(shallow.join("f"), "x").unwrap();
    let sha = Sha::new(common::add_and_commit(&shallow, "wip"));

    // Sever the only path back to a reachable origin: `--unshallow` has
    // nothing to fetch from.
    Command::new("git")
        .args(["remote", "remove", "origin"])
        .current_dir(&shallow)
        .output()
        .unwrap();

    let clone =
        clone_pool::testing::allocated_clone_for_tests(shallow.clone(), repo.root().to_path_buf());
    let err = repo
        .retain_commits(&clone, "job", std::slice::from_ref(&sha))
        .unwrap_err();
    assert!(
        format!("{err}").contains("shallow"),
        "error should explain the source is shallow and undeepenable: {err}"
    );

    // No partial import: the mirror holds neither the object nor a ref
    // for it.
    let mirror = repo.source_path();
    assert!(
        !repo.retain_reachable_in_namespace("job", &sha).unwrap(),
        "no ref must be created for a failed import"
    );
    let obj_check = Command::new("git")
        .args(["cat-file", "-e", sha.as_str()])
        .current_dir(&mirror)
        .output()
        .unwrap();
    assert!(
        !obj_check.status.success(),
        "no object must be imported for a failed import"
    );
}

/// A shallow `clone_dir` with an unreachable origin must not fail
/// `retain_commits` when every requested sha is already retained: the
/// call needs no object transfer, so it must stay a no-op rather than
/// paying for (or failing on) a deepen nothing needs.
#[test]
fn retain_commits_is_a_no_op_for_an_undeepenable_source_when_already_retained() {
    let (_tmp_up, upstream, _work, main_tip) = upstream_with_main();
    let up = upstream.to_str().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    repo.init(up, Some("main")).unwrap();

    // Retain `main_tip` once, from a normal (non-shallow, reachable)
    // clone, so the mirror already has it.
    let slot = tmp.path().join("slot");
    let clone = repo.allocate(&slot, main_tip.as_str()).unwrap();
    repo.retain_commits(&clone, "job-a", std::slice::from_ref(&main_tip))
        .unwrap();
    let mirror = repo.source_path();
    assert!(
        Command::new("git")
            .args(["cat-file", "-e", main_tip.as_str()])
            .current_dir(&mirror)
            .output()
            .unwrap()
            .status
            .success(),
        "precondition: main_tip already in the mirror"
    );

    // A second, unrelated source: shallow and undeepenable. It need not
    // even contain `main_tip` — the mirror already has it, so no import,
    // and therefore no deepen, should ever be attempted from this source.
    let shallow = tmp.path().join("shallow");
    let clone_out = Command::new("git")
        .args(["clone", "--depth", "1", &format!("file://{up}")])
        .arg(&shallow)
        .output()
        .unwrap();
    assert!(clone_out.status.success(), "{clone_out:?}");
    assert!(
        shallow.join(".git/shallow").exists(),
        "fixture must actually be shallow"
    );
    Command::new("git")
        .args(["remote", "remove", "origin"])
        .current_dir(&shallow)
        .output()
        .unwrap();

    let undeepenable_clone =
        clone_pool::testing::allocated_clone_for_tests(shallow.clone(), repo.root().to_path_buf());
    repo.retain_commits(
        &undeepenable_clone,
        "job-b",
        std::slice::from_ref(&main_tip),
    )
    .expect("a no-op replay must succeed even from an undeepenable shallow source");

    // The second namespace still got its own anchor (existing behavior:
    // an already-present object still needs the caller's own ref).
    assert!(
        Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                &format!("refs/retained/wip/job-b,/{main_tip}")
            ])
            .current_dir(&mirror)
            .output()
            .unwrap()
            .status
            .success(),
        "job-b's own anchor must still be created for the already-present sha"
    );

    // And the shallow source itself was left untouched — no deepen ran.
    assert!(
        shallow.join(".git/shallow").exists(),
        "the undeepenable source must not have been touched"
    );
}

/// A probe that cannot run at all must surface as an error, not collapse
/// into `NotHeld`: that verdict is indistinguishable from a permanent miss
/// to a caller deciding whether work was lost.
#[test]
fn a_failed_probe_is_an_error_not_a_verdict_of_not_held() {
    let (_tmp_up, upstream, _work, _main_tip) = upstream_with_main();
    let up = upstream.to_str().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    let base = repo.init(up, Some("main")).unwrap();
    repo.record_merged(&base).unwrap();
    assert_eq!(repo.reachable(&base).unwrap(), Reachable::Held);

    // Corrupt the mirror's config so git cannot run there at all.
    std::fs::write(repo.source_path().join("config"), "[core\nbroken").unwrap();
    assert!(repo.reachable(&base).is_err(), "probe failure must surface");
}

/// Overwrite the loose ref file for `refname` in `mirror` with bytes that
/// are not an object id — a corrupt ref git will skip with a warning.
fn corrupt_ref(mirror: &std::path::Path, refname: &str) {
    let path = mirror.join(refname);
    assert!(
        path.exists(),
        "fixture ref must be loose: {}",
        path.display()
    );
    std::fs::write(&path, "not-an-object-id\n").unwrap();
}

/// A corrupt merged-ledger entry is not proof the sha is unheld:
/// `reachable` must report that it could not tell, not `NotHeld`.
#[test]
fn reachable_errors_on_a_corrupt_ledger_ref() {
    let (_tmp_up, upstream, _work, _main_tip) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    let base = repo.init(upstream.to_str().unwrap(), Some("main")).unwrap();
    repo.record_merged(&base).unwrap();
    corrupt_ref(
        &repo.source_path(),
        &format!("refs/retained/merged/{}", base.as_str()),
    );

    let got = repo.reachable(&base);
    assert!(
        got.is_err(),
        "a corrupt ledger ref must not read as NotHeld: {got:?}"
    );
}

/// A corrupt retained-WIP ref is not proof the sha is unheld either.
#[test]
fn reachable_errors_on_a_corrupt_wip_ref() {
    let (_tmp_up, upstream, _work, _main_tip) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    let base = repo.init(upstream.to_str().unwrap(), Some("main")).unwrap();
    repo.retain_borrowed("job", &base).unwrap();
    corrupt_ref(
        &repo.source_path(),
        &format!("refs/retained/wip/job,/{}", base.as_str()),
    );

    let got = repo.reachable(&base);
    assert!(
        got.is_err(),
        "a corrupt WIP ref must not read as NotHeld: {got:?}"
    );
}

/// `drop_retained` must not report success over a namespace holding a ref
/// it could not read: a skipped broken ref is neither deleted nor reported.
#[test]
fn dropping_a_namespace_with_a_corrupt_ref_reports_failure() {
    let (_tmp_up, upstream, _work, _main_tip) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    let base = repo.init(upstream.to_str().unwrap(), Some("main")).unwrap();
    repo.retain_borrowed("job/a", &base).unwrap();
    repo.retain_borrowed("job/b", &base).unwrap();
    corrupt_ref(
        &repo.source_path(),
        &format!("refs/retained/wip/job,/b,/{}", base.as_str()),
    );

    let got = repo.drop_retained("job");
    assert!(
        got.is_err(),
        "a drop that skipped a broken ref must not succeed"
    );
    assert!(
        repo.retain_reachable_in_namespace("job/a", &base).unwrap(),
        "a failed drop removes nothing"
    );
}

/// `retain_borrowed` calls into overlapping namespaces all land. The
/// overlap is the sharpest one: `proj` and `proj/<sha>` anchoring the same
/// sha, whose unencoded ref paths would be `…/proj/<sha>` and
/// `…/proj/<sha>/<sha>` — one a file where the other needs a directory,
/// which git refuses. The encoding is what prevents that; the conflict
/// would occur whatever the order. Each pair is issued from threads
/// released together, but the retain lock serializes their writes, so this
/// also shows that calls racing for the lock both complete.
#[test]
fn borrows_into_overlapping_namespaces_all_land() {
    let (_tmp_up, upstream, _work, _main_tip) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    let base = repo.init(upstream.to_str().unwrap(), Some("main")).unwrap();

    for round in 0..10 {
        let parent = format!("proj{round}");
        let child = format!("{parent}/{}", base.as_str());
        let barrier = std::sync::Barrier::new(2);
        let (a, b) = std::thread::scope(|s| {
            let ta = s.spawn(|| {
                barrier.wait();
                repo.retain_borrowed(&parent, &base)
            });
            let tb = s.spawn(|| {
                barrier.wait();
                repo.retain_borrowed(&child, &base)
            });
            (ta.join().unwrap(), tb.join().unwrap())
        });
        assert!(matches!(a, Ok(true)), "round {round} parent: {a:?}");
        assert!(matches!(b, Ok(true)), "round {round} child: {b:?}");
        for ns in [&parent, &child] {
            assert!(
                repo.retain_reachable_in_namespace(ns, &base).unwrap(),
                "round {round}: {ns} holds its own ref"
            );
        }
    }
}

/// A pool directory whose path contains `:` works: the import quarantine
/// names the mirror's object store in `GIT_ALTERNATE_OBJECT_DIRECTORIES`,
/// a `:`-separated list, so the path is quoted there.
#[test]
fn a_pool_path_containing_a_colon_retains() {
    let (_tmp_up, upstream, _work, main_tip) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::open(tmp.path().join("po:ol")).repo("r");
    repo.init(upstream.to_str().unwrap(), Some("main")).unwrap();
    let dest = tmp.path().join("clone");
    let clone = repo.allocate(&dest, main_tip.as_str()).unwrap();
    std::fs::write(dest.join("f"), "x\n").unwrap();
    let wip = Sha::new(common::add_and_commit(&dest, "wip"));

    repo.retain_commits(&clone, "job", std::slice::from_ref(&wip))
        .unwrap();
    assert_eq!(repo.reachable(&wip).unwrap(), Reachable::Held);
}
