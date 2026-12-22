//! Turning a completed attempt into a branch.

use super::{baseline_ref, load};
use crate::{Error, Result, diff, snapshot, store::Repo};

pub fn adopt(repo: &Repo, target: &str, name: Option<&str>) -> Result<String> {
    let invalid = || Error::Usage("Expected a completed run_id/n".into());
    let (id, n) = target.split_once('/').ok_or_else(invalid)?;
    let n: usize = n.parse().map_err(|_| invalid())?;
    let run = load(repo, Some(id))?;
    let a = run
        .attempts
        .get(n.checked_sub(1).ok_or_else(invalid)?)
        .filter(|a| a.status == "completed")
        .ok_or_else(invalid)?;
    let reference = format!("refs/saw/runs/{id}/{n}");
    let oid = repo.git().run(&["rev-parse", "--verify", &reference])?;
    if a.result.as_deref() != Some(oid.trim()) {
        return Err(invalid());
    }
    let evidence = repo
        .git()
        .run(&["show-ref", "--verify", "--hash", &baseline_ref(id, n)])
        .map_err(|_| Error::Operational("Missing attempt baseline evidence; rerun race".into()))?;
    let baseline = evidence.trim();
    if a.baseline.as_deref() != Some(baseline) {
        return Err(Error::Operational("Attempt baseline mismatch".into()));
    }
    let pinned_base = repo.git().run(&[
        "show-ref",
        "--verify",
        "--hash",
        &format!("refs/saw/runs/{id}/base"),
    ])?;
    if run.base != pinned_base.trim() {
        return Err(Error::Operational("Run base mismatch".into()));
    }
    let branch = name.map_or_else(|| format!("saw/{id}-{n}"), str::to_owned);
    let base = snapshot::resolve(repo, &run.base)?;
    let parent = repo
        .git()
        .run(&["rev-parse", "--verify", &format!("{}^", base.id)])?;
    let parent = parent.trim();
    let original = repo
        .git()
        .run(&["rev-parse", &format!("{parent}^{{tree}}")])?;
    if baseline.len() != parent.len() || !baseline.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let result = repo
        .git()
        .run(&["rev-parse", &format!("{}^{{tree}}", oid.trim())])?;
    let dirty = diff::diff_trees(repo.git(), original.trim(), baseline)?;
    let mut records = String::new();
    for ch in diff::diff_trees(repo.git(), baseline, result.trim())? {
        if snapshot::sensitive(&ch.path)
            || dirty.iter().any(|d| {
                d.path == ch.path
                    || d.path.starts_with(&format!("{}/", ch.path))
                    || ch.path.starts_with(&format!("{}/", d.path))
            })
        {
            return Err(Error::Usage(
                "Adoption conflicts with baseline edits; review manually".into(),
            ));
        }
        records.push_str(&format!("{} {}\t{}\0", ch.new_mode, ch.new_oid, ch.path));
    }
    let tree = snapshot::tree_from_index(repo, Some(parent), &records)?;
    let commit = repo.git().run(&[
        "commit-tree",
        &tree,
        "-p",
        parent,
        "-m",
        &format!("Adopt {id}/{n}"),
    ])?;
    repo.git().run(&["branch", "--", &branch, commit.trim()])?;
    Ok(branch)
}
