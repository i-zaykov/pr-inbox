// Releases: each repo releases the way it already does. A repo with a `release.yml` workflow (bi-dbt's
// "Manual Release") runs it; the others get a GitHub release tagged on the default branch's head commit with
// generated notes, one patch above the latest (v4.4.10 -> v4.4.11, 1.3.5 -> 1.3.6). A repo with neither
// has no release step, so Merge & release only merges there. Either way a release first waits for the
// default branch's checks on that commit and releases nothing when one fails.
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::github::{check_states, is_full_sha, safe_ref, Ci, FAILED};
use crate::util::{first_line, now_ms, parse_iso, sh, Output};

/// How long a repo's plan is reused before GitHub is asked again; a release drops it at once.
const PLAN_TTL_MS: u64 = 5 * 60_000;

/// How long a release waits for the default branch's checks, and how often it looks.
const CHECKS_WAIT: Duration = Duration::from_secs(25 * 60);
const CHECKS_POLL: Duration = Duration::from_secs(15);

/// A commit that still has no checks this long after it was made runs no CI, so it releases without them.
const CHECKS_GRACE_MS: u64 = 2 * 60_000;

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    Workflow,
    Tag,
    None,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub repo: String,
    pub branch: String,
    pub method: Method,
    pub latest: Option<String>,
    /// The tag a release would create; None for a workflow, which picks its own version.
    pub next: Option<String>,
    /// Commits on the default branch since the latest release; None when there is no release to count from.
    pub unreleased: Option<u64>,
}

#[derive(Serialize, Default)]
pub struct Plans {
    plans: HashMap<String, Plan>,
    /// Repos GitHub could not answer for, with the reason.
    errors: HashMap<String, String>,
    /// Releases still running, by repo, with what each waits for.
    releasing: HashMap<String, String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Released {
    message: String,
    link: Option<String>,
}

/// `owner/name`, the only form a release request accepts.
pub fn is_repo(s: &str) -> bool {
    let word = |p: &str| !p.is_empty() && p != "." && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    matches!(s.split('/').collect::<Vec<_>>()[..], [owner, name] if word(owner) && word(name))
}

fn bump_patch(tag: &str) -> Option<String> {
    let (prefix, rest) = tag.strip_prefix('v').map(|r| ("v", r)).unwrap_or(("", tag));
    let nums: Vec<u64> = rest.split('.').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    let [major, minor, patch] = nums[..] else { return None };
    Some(format!("{prefix}{major}.{minor}.{}", patch + 1))
}

fn method_of(has_workflow: bool, latest: Option<&str>) -> Method {
    match (has_workflow, latest) {
        (true, _) => Method::Workflow,
        (false, Some(_)) => Method::Tag,
        (false, None) => Method::None,
    }
}

/// A `gh api` lookup: the value, None when GitHub answered 404, or the error that kept it from answering.
fn lookup(out: &Output) -> Result<Option<String>, String> {
    if out.code == 0 {
        return Ok(Some(out.stdout.trim().to_string()).filter(|s| !s.is_empty()));
    }
    if out.stderr.contains("HTTP 404") {
        return Ok(None);
    }
    Err(first_line(&out.stderr))
}

async fn fetch(repo: &str) -> Result<Plan, String> {
    let t = Duration::from_secs(30);
    let api = |path: String, jq: &'static str| async move { sh("gh", &["api", &path, "--jq", jq], t).await };
    let (latest, info, workflow) = tokio::join!(
        api(format!("repos/{repo}/releases/latest"), ".tag_name"),
        api(format!("repos/{repo}"), ".default_branch"),
        api(format!("repos/{repo}/contents/.github/workflows/release.yml"), ".name"),
    );
    let branch = lookup(&info)?.filter(|b| safe_ref(b)).ok_or_else(|| format!("GitHub did not give {repo}'s default branch"))?;
    let latest = lookup(&latest)?;
    let method = method_of(lookup(&workflow)?.is_some(), latest.as_deref());
    let unreleased = match latest.as_deref().filter(|tag| safe_ref(tag)) {
        Some(tag) => lookup(&api(format!("repos/{repo}/compare/{tag}...{branch}"), ".ahead_by").await)?.and_then(|n| n.parse().ok()),
        None => None,
    };
    Ok(Plan {
        repo: repo.to_string(),
        next: latest.as_deref().and_then(bump_patch).filter(|_| method == Method::Tag),
        branch,
        method,
        latest,
        unreleased,
    })
}

/// Cuts one release of `repo`, once its default branch's checks pass on the commit it releases. `note`
/// hears what the release is waiting for.
async fn run_release(repo: &str, note: &(dyn Fn(String) + Sync)) -> Result<Released, String> {
    // Decided from GitHub as it is now, never from a plan the page saw minutes ago.
    let p = fetch(repo).await?;
    let name = repo.rsplit('/').next().unwrap_or(repo);
    if p.unreleased == Some(0) {
        return Err(format!("Nothing new on {} since {}", p.branch, p.latest.unwrap_or_default()));
    }
    let tag = match p.method {
        Method::Tag => Some(p.next.clone().ok_or_else(|| format!("Could not work out the version after {}", p.latest.clone().unwrap_or_default()))?),
        Method::Workflow => None,
        Method::None => return Err(format!("{name} has no releases yet. Create the first one on GitHub.")),
    };
    let deadline = Instant::now() + CHECKS_WAIT;
    let mut sha = wait_for_checks(repo, &p.branch, head(repo, &p.branch).await?, deadline, note).await?;
    let t = Duration::from_secs(120);
    let Some(tag) = tag else {
        // `gh workflow run` takes a branch, not a commit, so the workflow releases whatever the branch holds when
        // it starts. A commit that landed during the wait gets a wait of its own first.
        loop {
            let now = head(repo, &p.branch).await?;
            if now == sha {
                break;
            }
            sha = wait_for_checks(repo, &p.branch, now, deadline, note).await?;
        }
        let out = sh("gh", &["workflow", "run", "release.yml", "-R", repo, "--ref", &p.branch], t).await;
        if out.code != 0 {
            return Err(first_line(&out.stderr));
        }
        return Ok(Released { message: format!("Started {name}'s release workflow"), link: Some(format!("https://github.com/{repo}/actions/workflows/release.yml")) });
    };
    // The checked commit, not the branch: a merge that landed during the wait stays out of this release unless it
    // cancelled one of this commit's checks, and then the wait moved on to it.
    let out = sh("gh", &["release", "create", &tag, "-R", repo, "--target", &sha, "--title", &tag, "--generate-notes"], t).await;
    if out.code != 0 {
        return Err(first_line(&out.stderr));
    }
    let link = Some(out.stdout.trim().to_string()).filter(|u| u.starts_with("https://"));
    Ok(Released { message: format!("Released {name} {tag}"), link })
}

/// The commit `branch` points at now.
async fn head(repo: &str, branch: &str) -> Result<String, String> {
    let out = sh("gh", &["api", &format!("repos/{repo}/git/ref/heads/{branch}"), "--jq", ".object.sha"], Duration::from_secs(30)).await;
    lookup(&out)?.filter(|sha| is_full_sha(sha)).ok_or_else(|| format!("GitHub did not give the commit {repo}'s {branch} is on"))
}

/// A commit's checks: its statuses, and the check runs of every check suite on it, a page of suites at a time.
const COMMIT_CHECKS: &str = r#"query($owner: String!, $name: String!, $oid: GitObjectID!, $endCursor: String) {
  repository(owner: $owner, name: $name) { object(oid: $oid) { ... on Commit {
    committedDate
    status { contexts { context state description targetUrl createdAt } }
    checkSuites(first: 100, after: $endCursor) { pageInfo { hasNextPage endCursor } nodes {
      status conclusion updatedAt app { name } workflowRun { event workflow { name } }
      checkRuns(first: 100) { nodes { __typename name status conclusion detailsUrl startedAt completedAt } }
    } }
  } } }
}"#;

/// What a commit's checks say at one look.
#[derive(Debug)]
struct Look {
    /// Each check by name, its newest run only, and whether that run was cancelled.
    checks: Vec<(String, Ci, bool)>,
    /// Workflows and apps not finished yet. A job that waits on another job has no check until it starts, so
    /// a workflow whose checks all finished may still add one.
    unfinished: Vec<String>,
    /// Milliseconds since the commit was made.
    age_ms: u64,
}

/// Reads the pages `COMMIT_CHECKS` returned.
fn look_at(pages: &[Value], now: u64) -> Result<Look, String> {
    let mut contexts = Vec::new();
    let mut unfinished = Vec::new();
    let mut committed = None;
    for page in pages {
        let commit = page.pointer("/data/repository/object").filter(|c| c.is_object()).ok_or("GitHub did not return the commit")?;
        committed = committed.or_else(|| commit["committedDate"].as_str().and_then(parse_iso));
        contexts.extend(commit.pointer("/status/contexts").and_then(Value::as_array).into_iter().flatten().cloned());
        for suite in commit.pointer("/checkSuites/nodes").and_then(Value::as_array).into_iter().flatten() {
            let workflow = &suite["workflowRun"];
            // Only a push tests this commit. Scheduled, hand-started and workflow_run runs attach to whichever
            // commit heads the branch when they start, so a watchdog or another PR's bot must not decide a release.
            if workflow.is_object() && workflow["event"].as_str() != Some("push") {
                continue;
            }
            let runs = suite.pointer("/checkRuns/nodes").and_then(Value::as_array).cloned().unwrap_or_default();
            let name = workflow.pointer("/workflow/name").or(suite.pointer("/app/name")).and_then(Value::as_str).unwrap_or("a check suite");
            // Every app allowed to post checks gets a queued suite on each push, and most never post one. A
            // workflow run always does.
            let will_run = !runs.is_empty() || workflow.is_object();
            if will_run && matches!(suite["status"].as_str(), Some("QUEUED" | "IN_PROGRESS" | "PENDING" | "REQUESTED")) {
                unfinished.push(name.to_string());
            }
            // A workflow that fails before any job starts (a broken workflow file, a blocked action) leaves a red
            // suite with no checks, and only the suite says so.
            let conclusion = suite["conclusion"].as_str().unwrap_or("");
            if runs.is_empty() && workflow.is_object() && suite["status"] == "COMPLETED" && FAILED.contains(&conclusion) {
                contexts.push(json!({ "__typename": "CheckRun", "name": name, "status": "COMPLETED", "conclusion": conclusion, "completedAt": suite["updatedAt"] }));
            }
            contexts.extend(runs);
        }
    }
    let committed = committed.ok_or("GitHub did not say when the commit was made")?;
    Ok(Look { checks: check_states(&contexts), unfinished, age_ms: now.saturating_sub(committed) })
}

async fn read_checks(repo: &str, sha: &str) -> Result<Look, String> {
    let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
    let (query, owner, name, oid) = (format!("query={COMMIT_CHECKS}"), format!("owner={owner}"), format!("name={name}"), format!("oid={sha}"));
    let args = ["api", "graphql", "--paginate", "--slurp", "-f", &query, "-f", &owner, "-f", &name, "-f", &oid];
    let out = sh("gh", &args, Duration::from_secs(60)).await;
    if out.code != 0 {
        return Err(first_line(&out.stderr));
    }
    let pages: Vec<Value> = serde_json::from_str(&out.stdout).map_err(|_| "GitHub's answer was not JSON".to_string())?;
    look_at(&pages, now_ms())
}

/// What a release does about a commit's checks at one look.
#[derive(Debug, PartialEq)]
enum Gate {
    Pass,
    /// Refuse: these checks finished red.
    Fail(Vec<String>),
    /// These checks were cancelled and none failed. A newer commit superseding them says nothing about this one.
    Cancelled(Vec<String>),
    /// Look again: these checks or workflows are still going. Empty while a young commit has no checks yet.
    Wait(Vec<String>),
}

fn gate(look: &Look) -> Gate {
    let named = |ci: Ci| look.checks.iter().filter(|(_, c, _)| *c == ci).map(|(name, _, _)| name.clone()).collect::<Vec<_>>();
    let failed = named(Ci::Fail);
    if look.checks.iter().any(|(_, ci, cancelled)| *ci == Ci::Fail && !cancelled) {
        return Gate::Fail(failed);
    }
    if !failed.is_empty() {
        return Gate::Cancelled(failed);
    }
    let running = named(Ci::Running);
    if !running.is_empty() {
        return Gate::Wait(running);
    }
    if !look.unfinished.is_empty() {
        return Gate::Wait(look.unfinished.clone());
    }
    if look.checks.is_empty() && look.age_ms < CHECKS_GRACE_MS {
        return Gate::Wait(Vec::new());
    }
    Gate::Pass
}

/// Returns the commit whose checks passed: `sha`, or a newer head of `branch` when one cancelled `sha`'s checks.
/// Otherwise says why nothing may be released.
async fn wait_for_checks(repo: &str, branch: &str, mut sha: String, deadline: Instant, note: &(dyn Fn(String) + Sync)) -> Result<String, String> {
    loop {
        let short = sha[..7].to_string();
        let look = read_checks(repo, &sha).await;
        let waiting = match look.as_ref().map(gate) {
            Ok(Gate::Pass) => return Ok(sha),
            Ok(Gate::Fail(names)) => return Err(format!("{branch}'s checks failed on {short}: {}. Nothing was released", names.join(", "))),
            // A deploy pipeline that cancels a superseded commit's build leaves that commit unchecked, so the
            // release moves on to the commit that superseded it and waits for that one's checks instead.
            Ok(Gate::Cancelled(names)) => {
                let now = head(repo, branch).await?;
                if now == sha {
                    return Err(format!("{branch}'s checks were cancelled on {short}: {}. Nothing was released", names.join(", ")));
                }
                let moved = format!("A newer commit on {branch} cancelled checks on {short}. Waiting for {}'s checks", &now[..7]);
                sha = now;
                moved
            }
            Ok(Gate::Wait(names)) if names.is_empty() => format!("Waiting for {branch}'s checks on {short} to start"),
            Ok(Gate::Wait(names)) => format!("Waiting for {branch}'s checks on {short}, {} running", names.len()),
            // One look GitHub did not answer decides nothing, like a check still running.
            Err(e) => format!("Waiting for {branch}'s checks on {short}. GitHub did not answer: {e}"),
        };
        if Instant::now() >= deadline {
            return Err(match look {
                Err(e) => format!("Could not read {branch}'s checks on {short}: {e}. Nothing was released"),
                Ok(_) => format!("{branch}'s checks on {short} did not finish within {} minutes. Nothing was released", CHECKS_WAIT.as_secs() / 60),
            });
        }
        note(waiting);
        tokio::time::sleep(CHECKS_POLL).await;
    }
}

/// Where a repo's latest release stands, for the page to follow.
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Status {
    /// Still going. `note` says what it waits for.
    Running { note: String },
    Done(Released),
    Failed { error: String },
}

/// Release plans per repo, and each repo's latest release.
#[derive(Default)]
pub struct Releases {
    plans: Mutex<HashMap<String, (u64, Plan)>>,
    /// Since the server started. A running one refuses a second, so a double click never cuts two.
    status: Mutex<HashMap<String, Status>>,
}

impl Releases {
    /// How each repo would release now. Plans younger than five minutes are reused; the rest are
    /// fetched at once. Releases still running come along, so a reloaded page picks them up again.
    pub async fn plans(&self, repos: Vec<String>) -> Plans {
        let now = now_ms();
        let mut out = Plans::default();
        let mut stale = Vec::new();
        {
            let cache = self.plans.lock().unwrap();
            for repo in repos {
                match cache.get(&repo) {
                    Some((at, plan)) if now.saturating_sub(*at) < PLAN_TTL_MS => {
                        out.plans.insert(repo, plan.clone());
                    }
                    _ => stale.push(repo),
                }
            }
        }
        let fetches: Vec<_> = stale.into_iter().map(|repo| tokio::spawn(async move { (fetch(&repo).await, repo) })).collect();
        for task in fetches {
            match task.await {
                Ok((Ok(plan), repo)) => {
                    self.plans.lock().unwrap().insert(repo.clone(), (now, plan.clone()));
                    out.plans.insert(repo, plan);
                }
                Ok((Err(e), repo)) => {
                    out.errors.insert(repo, e);
                }
                Err(_) => {}
            }
        }
        for (repo, status) in self.status.lock().unwrap().iter() {
            if let Status::Running { note } = status {
                out.releasing.insert(repo.clone(), note.clone());
            }
        }
        out
    }

    /// Starts one release of `repo` the way it releases and returns at once. Waiting for the checks can take
    /// many minutes, longer than a request from the page should stay open, so the page follows it through
    /// `status`. It runs to the end even when the page goes away, so a release is never left half made.
    pub fn start(self: &Arc<Self>, repo: &str) -> Result<(), String> {
        {
            let mut status = self.status.lock().unwrap();
            if matches!(status.get(repo), Some(Status::Running { .. })) {
                return Err("A release of this repo is already running".into());
            }
            status.insert(repo.to_string(), Status::Running { note: "Releasing".into() });
        }
        let (this, repo) = (self.clone(), repo.to_string());
        tokio::spawn(async move {
            let run = {
                let (this, repo) = (this.clone(), repo.clone());
                tokio::spawn(async move { run_release(&repo, &|note| this.set(&repo, Status::Running { note })).await })
            };
            let end = match run.await {
                Ok(Ok(done)) => Status::Done(done),
                Ok(Err(error)) => Status::Failed { error },
                Err(_) => Status::Failed { error: "Releasing crashed".into() },
            };
            this.plans.lock().unwrap().remove(&repo);
            this.set(&repo, end);
        });
        Ok(())
    }

    fn set(&self, repo: &str, status: Status) {
        self.status.lock().unwrap().insert(repo.to_string(), status);
    }

    /// The latest release of `repo` since the server started, running or finished.
    pub fn status(&self, repo: &str) -> Option<Status> {
        self.status.lock().unwrap().get(repo).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MERGED: &str = "2026-12-08T09:57:29Z";

    fn run(name: &str, status: &str, conclusion: Option<&str>, at: &str) -> Value {
        json!({ "__typename": "CheckRun", "name": name, "status": status, "conclusion": conclusion, "startedAt": at, "completedAt": conclusion.map(|_| at) })
    }

    fn done(name: &str, conclusion: &str) -> Value {
        run(name, "COMPLETED", Some(conclusion), "2026-12-08T10:00:00Z")
    }

    fn workflow(name: &str, event: &str, status: &str, runs: Vec<Value>) -> Value {
        json!({ "status": status, "app": { "name": "GitHub Actions" }, "workflowRun": { "event": event, "workflow": { "name": name } }, "checkRuns": { "nodes": runs } })
    }

    fn app(name: &str, status: &str, runs: Vec<Value>) -> Value {
        json!({ "status": status, "app": { "name": name }, "workflowRun": null, "checkRuns": { "nodes": runs } })
    }

    fn page(statuses: Vec<Value>, suites: Vec<Value>) -> Value {
        json!({ "data": { "repository": { "object": { "committedDate": MERGED, "status": if statuses.is_empty() { Value::Null } else { json!({ "contexts": statuses }) }, "checkSuites": { "nodes": suites } } } } })
    }

    /// The gate's answer `minutes` after the commit was made.
    fn gate_after(minutes: u64, pages: &[Value]) -> Gate {
        gate(&look_at(pages, parse_iso(MERGED).unwrap() + minutes * 60_000).unwrap())
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_release_goes_ahead_once_every_check_passed() {
        let ci = workflow("CI", "push", "COMPLETED", vec![done("Tests + typecheck", "SUCCESS"), done("Docker image", "SKIPPED"), done("Lint", "NEUTRAL")]);
        let deploy = app("Google Cloud Build", "COMPLETED", vec![done("cloud-run-instagram-dm-crm (bi-lenus-prod)", "SUCCESS")]);
        let status = json!({ "context": "ci/legacy", "state": "SUCCESS", "createdAt": "2026-12-08T10:00:00Z" });
        assert_eq!(gate_after(4, &[page(vec![status], vec![ci, deploy])]), Gate::Pass);
    }

    #[test]
    fn a_check_that_finished_red_refuses_the_release_and_is_named() {
        for conclusion in ["FAILURE", "TIMED_OUT", "ACTION_REQUIRED", "STARTUP_FAILURE"] {
            let ci = workflow("CI", "push", "COMPLETED", vec![done("Tests + typecheck", conclusion), done("Browser smoke", "SUCCESS")]);
            assert_eq!(gate_after(4, &[page(vec![], vec![ci])]), Gate::Fail(names(&["Tests + typecheck"])), "{conclusion}");
        }
        for state in ["FAILURE", "ERROR"] {
            let status = json!({ "context": "ci/legacy", "state": state, "createdAt": "2026-12-08T10:00:00Z" });
            assert_eq!(gate_after(4, &[page(vec![status], vec![])]), Gate::Fail(names(&["ci/legacy"])), "{state}");
        }
        // A failure decides at once; the checks still running cannot undo it.
        let ci = workflow("CI", "push", "IN_PROGRESS", vec![done("Tests (3/3)", "FAILURE"), run("Browser smoke", "IN_PROGRESS", None, "2026-12-08T09:58:00Z")]);
        assert_eq!(gate_after(1, &[page(vec![], vec![ci])]), Gate::Fail(names(&["Tests (3/3)"])));
    }

    #[test]
    fn a_running_check_or_an_unfinished_workflow_waits() {
        let ci = workflow("CI", "push", "IN_PROGRESS", vec![done("Tests (1/3)", "SUCCESS"), run("Tests (2/3)", "QUEUED", None, "")]);
        assert_eq!(gate_after(1, &[page(vec![], vec![ci])]), Gate::Wait(names(&["Tests (2/3)"])));
        let pending = json!({ "context": "ci/legacy", "state": "PENDING", "createdAt": "2026-12-08T09:58:00Z" });
        assert_eq!(gate_after(1, &[page(vec![pending], vec![])]), Gate::Wait(names(&["ci/legacy"])));
        // Between two jobs: every check so far finished, and the job that needs them has none yet.
        let between = workflow("CI", "push", "IN_PROGRESS", vec![done("Tests (1/3)", "SUCCESS")]);
        assert_eq!(gate_after(3, &[page(vec![], vec![between])]), Gate::Wait(names(&["CI"])));
        // A workflow still waiting for a runner has no checks yet either.
        assert_eq!(gate_after(3, &[page(vec![], vec![workflow("CI", "push", "QUEUED", vec![])])]), Gate::Wait(names(&["CI"])));
    }

    #[test]
    fn a_commit_without_checks_waits_for_them_to_appear_then_releases_without() {
        assert_eq!(gate_after(0, &[page(vec![], vec![])]), Gate::Wait(vec![]));
        assert_eq!(gate_after(1, &[page(vec![], vec![])]), Gate::Wait(vec![]));
        assert_eq!(gate_after(2, &[page(vec![], vec![])]), Gate::Pass);
        assert_eq!(gate_after(600, &[page(vec![], vec![])]), Gate::Pass);
    }

    #[test]
    fn the_newest_run_of_a_check_is_the_one_that_counts() {
        let rerun = |first: &str, second: &str| {
            let runs = vec![run("Tests + typecheck", "COMPLETED", Some(first), "2026-12-08T10:00:00Z"), run("Tests + typecheck", "COMPLETED", Some(second), "2026-12-08T10:09:00Z")];
            gate_after(12, &[page(vec![], vec![workflow("CI", "push", "COMPLETED", runs)])])
        };
        assert_eq!(rerun("FAILURE", "SUCCESS"), Gate::Pass);
        assert_eq!(rerun("SUCCESS", "FAILURE"), Gate::Fail(names(&["Tests + typecheck"])));
        let queued = workflow("CI", "push", "IN_PROGRESS", vec![done("Tests + typecheck", "FAILURE"), run("Tests + typecheck", "QUEUED", None, "")]);
        assert_eq!(gate_after(12, &[page(vec![], vec![queued])]), Gate::Wait(names(&["Tests + typecheck"])));
    }

    #[test]
    fn watchdogs_and_apps_that_never_post_a_check_are_left_out() {
        let ci = workflow("CI", "push", "COMPLETED", vec![done("Tests + typecheck", "SUCCESS")]);
        let watchdog = workflow("Pipeline health", "schedule", "COMPLETED", vec![done("worker_runs heartbeat", "FAILURE")]);
        let watching = workflow("Release watch", "schedule", "IN_PROGRESS", vec![run("release-watch", "IN_PROGRESS", None, "2026-12-08T10:13:00Z")]);
        let by_hand = workflow("Manual Release", "workflow_dispatch", "COMPLETED", vec![done("release", "FAILURE")]);
        let silent = app("Sentry", "QUEUED", vec![]);
        assert_eq!(gate_after(20, &[page(vec![], vec![ci, watchdog, watching, by_hand, silent])]), Gate::Pass);
    }

    #[test]
    fn a_cancelled_check_is_told_apart_from_a_failed_one() {
        let deploy = |conclusion: &str| app("Google Cloud Build", "COMPLETED", vec![done("cloud-run-instagram-dm-crm (bi-lenus-prod)", conclusion)]);
        let ci = workflow("CI", "push", "COMPLETED", vec![done("Tests + typecheck", "SUCCESS")]);
        assert_eq!(gate_after(5, &[page(vec![], vec![ci.clone(), deploy("CANCELLED")])]), Gate::Cancelled(names(&["cloud-run-instagram-dm-crm (bi-lenus-prod)"])));
        let red = workflow("CI", "push", "COMPLETED", vec![done("Tests + typecheck", "FAILURE")]);
        assert_eq!(gate_after(5, &[page(vec![], vec![red, deploy("CANCELLED")])]), Gate::Fail(names(&["Tests + typecheck", "cloud-run-instagram-dm-crm (bi-lenus-prod)"])));
        assert_eq!(gate_after(5, &[page(vec![], vec![ci, deploy("SUCCESS")])]), Gate::Pass);
    }

    #[test]
    fn a_workflow_that_failed_before_any_job_started_refuses_the_release() {
        let suite = |status: &str, conclusion: &str| {
            let mut s = workflow("CI", "push", status, vec![]);
            s["conclusion"] = json!(conclusion);
            s["updatedAt"] = json!("2026-12-08T09:58:00Z");
            s
        };
        let security = workflow("Security", "push", "COMPLETED", vec![done("Secret detection", "SUCCESS")]);
        assert_eq!(gate_after(5, &[page(vec![], vec![suite("COMPLETED", "STARTUP_FAILURE"), security.clone()])]), Gate::Fail(names(&["CI"])));
        assert_eq!(gate_after(5, &[page(vec![], vec![suite("COMPLETED", "FAILURE"), security.clone()])]), Gate::Fail(names(&["CI"])));
        assert_eq!(gate_after(5, &[page(vec![], vec![suite("COMPLETED", "CANCELLED"), security.clone()])]), Gate::Cancelled(names(&["CI"])));
        assert_eq!(gate_after(5, &[page(vec![], vec![suite("COMPLETED", "SUCCESS"), security.clone()])]), Gate::Pass);
        // A suite that has checks is decided by them, so its own conclusion never names it twice.
        let mut red = workflow("CI", "push", "COMPLETED", vec![done("Tests + typecheck", "FAILURE")]);
        red["conclusion"] = json!("FAILURE");
        assert_eq!(gate_after(5, &[page(vec![], vec![red, security])]), Gate::Fail(names(&["Tests + typecheck"])));
    }

    #[test]
    fn only_workflows_a_push_started_decide_a_release() {
        let ci = workflow("CI", "push", "COMPLETED", vec![done("Tests + typecheck", "SUCCESS")]);
        // Another PR's bot run attaches to the branch head too; it says nothing about this commit.
        let steward = workflow("PR Steward", "workflow_run", "COMPLETED", vec![done("report", "FAILURE")]);
        let commenting = workflow("Claude", "issue_comment", "IN_PROGRESS", vec![run("claude", "IN_PROGRESS", None, "2026-12-08T10:01:00Z")]);
        let status = workflow("On status", "status", "QUEUED", vec![]);
        assert_eq!(gate_after(5, &[page(vec![], vec![ci, steward, commenting, status])]), Gate::Pass);
    }

    #[test]
    fn the_page_reads_a_release_by_its_state() {
        let done = Status::Done(Released { message: "Released api v1.6.90".into(), link: None });
        assert_eq!(serde_json::to_value(done).unwrap(), json!({ "state": "done", "message": "Released api v1.6.90", "link": null }));
        assert_eq!(serde_json::to_value(Status::Running { note: "Releasing".into() }).unwrap(), json!({ "state": "running", "note": "Releasing" }));
        assert_eq!(serde_json::to_value(Status::Failed { error: "no".into() }).unwrap(), json!({ "state": "failed", "error": "no" }));
    }

    #[test]
    fn suites_on_every_page_count() {
        let first = page(vec![], vec![workflow("CI", "push", "COMPLETED", vec![done("Tests + typecheck", "SUCCESS")])]);
        let second = page(vec![], vec![workflow("Security", "push", "COMPLETED", vec![done("Secret detection", "FAILURE")])]);
        assert_eq!(gate_after(5, &[first, second]), Gate::Fail(names(&["Secret detection"])));
        assert!(look_at(&[json!({ "data": { "repository": { "object": null } } })], 0).is_err());
    }

    #[test]
    fn the_next_tag_is_one_patch_up_with_the_same_prefix() {
        assert_eq!(bump_patch("v4.4.10").as_deref(), Some("v4.4.11"));
        assert_eq!(bump_patch("1.3.5").as_deref(), Some("1.3.6"));
        assert_eq!(bump_patch("v1.6.0").as_deref(), Some("v1.6.1"));
        for odd in ["v2.0", "v1.2.3-rc1", "release-7", "v1.2.3.4", ""] {
            assert_eq!(bump_patch(odd), None, "{odd}");
        }
    }

    #[test]
    fn a_release_workflow_wins_over_tagging() {
        assert_eq!(method_of(true, Some("v2.66.31")), Method::Workflow);
        assert_eq!(method_of(true, None), Method::Workflow);
        assert_eq!(method_of(false, Some("v4.4.10")), Method::Tag);
        assert_eq!(method_of(false, None), Method::None);
    }

    #[test]
    fn a_404_means_missing_and_any_other_failure_is_an_error() {
        let out = |code, stdout: &str, stderr: &str| Output { code, stdout: stdout.into(), stderr: stderr.into() };
        assert_eq!(lookup(&out(0, "v4.4.10\n", "")), Ok(Some("v4.4.10".into())));
        assert_eq!(lookup(&out(1, "", "gh: Not Found (HTTP 404)")), Ok(None));
        assert_eq!(lookup(&out(1, "", "error connecting to api.github.com")), Err("error connecting to api.github.com".into()));
    }

    #[test]
    fn only_owner_slash_name_is_a_repo() {
        assert!(is_repo("lenus-ehealth/airflow"));
        for bad in ["airflow", "a/b/c", "../etc", "a/..", "a/b?x=1", "a /b", "/b", "a/"] {
            assert!(!is_repo(bad), "{bad}");
        }
    }
}
