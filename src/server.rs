// The local HTTP API the page talks to. It listens on 127.0.0.1 only and answers only requests addressed
// to localhost (DNS rebinding cannot reach it). Every API call must carry a custom header: other sites
// cannot add one without a CORS preflight this server never answers, so they can neither read nor write.
use axum::{
    extract::{Path, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::auto_review::{self, AutoReview};
use crate::detail;
use crate::github::{is_pr_url, Cache, Lane, PrAction, Snapshot};
use crate::overview;
use crate::overnight;
use crate::release::{self, Releases};
use crate::reviews;
use crate::runs::{NewRun, RunError, Store};
use crate::util::{first_line, open_terminal, sh, shq, Output};
use crate::workspace;

const INDEX: &str = include_str!("../public/index.html");

struct App {
    store: Arc<Store>,
    prs: Arc<Cache>,
    releases: Arc<Releases>,
    overnight: Arc<overnight::Batch>,
    auto: Arc<AutoReview>,
    port: u16,
}

type Shared = Arc<App>;

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

impl IntoResponse for RunError {
    fn into_response(self) -> Response {
        match self {
            RunError::NotFound => err(StatusCode::NOT_FOUND, "No such run"),
            RunError::Busy(msg) => err(StatusCode::CONFLICT, msg),
            RunError::Invalid(msg) => err(StatusCode::BAD_REQUEST, msg),
            RunError::Failed(msg) => err(StatusCode::BAD_GATEWAY, format!("Could not set up the PR's worktree: {msg}")),
        }
    }
}

/// A host command's result as the page sees it: an error when it failed, not a quiet success.
fn done(out: Output, what: &str) -> Response {
    if out.code == 0 {
        Json(json!({ "ok": true })).into_response()
    } else {
        err(StatusCode::BAD_GATEWAY, format!("{what} failed: {}", first_line(&out.stderr)))
    }
}

fn refused(req: &Request, port: u16) -> Option<&'static str> {
    let header = |name: &str| req.headers().get(name).and_then(|v| v.to_str().ok());
    let ours = |value: &str, scheme: &str| value == format!("{scheme}localhost:{port}") || value == format!("{scheme}127.0.0.1:{port}");
    if !header("host").is_some_and(|h| ours(h, "")) {
        return Some("Wrong host");
    }
    let api = req.uri().path().starts_with("/api/");
    if api && header("x-pr-inbox") != Some("1") {
        return Some("Missing the PR Inbox header");
    }
    if header("origin").is_some_and(|o| !ours(o, "http://")) {
        return Some("Wrong origin");
    }
    None
}

async fn guard(State(app): State<Shared>, req: Request, next: Next) -> Response {
    if let Some(why) = refused(&req, app.port) {
        return err(StatusCode::FORBIDDEN, why);
    }
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("frame-ancestors 'none'"));
    res
}

async fn index() -> Html<&'static str> {
    Html(INDEX)
}

async fn health() -> Json<Value> {
    let t = Duration::from_secs(20);
    // GraphQL, not REST: the list reads GitHub over GraphQL, and a spent REST quota made `gh api user` fail
    // and showed you as signed out while the PRs still loaded.
    let (gh, auth, ver) = tokio::join!(
        sh("gh", &["api", "graphql", "-f", "query={viewer{login}}", "--jq", ".data.viewer.login"], t),
        sh("claude", &["auth", "status"], t),
        sh("claude", &["--version"], t),
    );
    let logged_in = serde_json::from_str::<Value>(&auth.stdout).is_ok_and(|v| v["loggedIn"] == true);
    Json(json!({
        "gh": { "ok": gh.code == 0, "error": (gh.code != 0).then(|| first_line(&gh.stderr)) },
        "claude": { "installed": ver.code == 0, "loggedIn": logged_in },
        "morning": overview::schedule_label(),
    }))
}

/// The PR list as the page reads it: the snapshot, plus the thermo-nuclear review standing of each of
/// your PRs that has one, keyed by PR URL.
#[derive(Serialize)]
struct PrList {
    #[serde(flatten)]
    snap: Snapshot,
    thermo: HashMap<String, reviews::Standing>,
}

/// Fetches the PR list for the page, and removes PR Inbox's worktrees of PRs on neither list (merged,
/// closed, or no longer waiting on you) when nothing in them is unsaved. A list GitHub sent only part of
/// skips that, so a PR that failed to load keeps its worktree.
#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    cached: bool,
}

/// The last PR list sent, kept on disk so a newly opened window draws it at once while the fresh one loads.
fn last_list_file() -> std::path::PathBuf {
    crate::util::data_dir().join("last-prs.json")
}

/// Fetches the PR list for the page, saves it as the last list, and removes PR Inbox's worktrees of PRs on
/// neither list (merged, closed, or no longer yours to look at).
async fn fresh_list(store: &Arc<Store>, prs: &Cache) -> Result<String, String> {
    let snap = prs.refresh().await?;
    if snap.warning.is_none() {
        let open: HashSet<(String, u64)> = snap.mine.iter().chain(&snap.others).map(|p| (p.name.clone(), p.number)).collect();
        let store = store.clone();
        tokio::spawn(async move { workspace::sweep(open, store.active_dirs()).await });
    }
    let ledger = reviews::load();
    let thermo = reviews::standings(&ledger, &snap.mine).await;
    let text = serde_json::to_string(&PrList { snap, thermo }).unwrap_or_default();
    if let Err(e) = crate::util::write_atomic(&last_list_file(), &text) {
        eprintln!("Could not save last-prs.json: {e}");
    }
    Ok(text)
}

/// Refreshes the saved list every minute, so a window opened or polling reads one under a minute old without
/// waiting on GitHub. Four inbox queries a minute cost GitHub's GraphQL limit about 5% of its hourly 5,000.
pub async fn keep_warm(store: Arc<Store>, prs: Arc<Cache>) {
    let mut every = tokio::time::interval(Duration::from_secs(60));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        every.tick().await;
        if let Err(e) = fresh_list(&store, &prs).await {
            eprintln!("Could not refresh the PR list: {e}");
        }
    }
}

async fn list_prs(State(app): State<Shared>, Query(q): Query<ListQuery>) -> Response {
    let text = if q.cached {
        match tokio::fs::read_to_string(last_list_file()).await {
            Ok(text) => text,
            Err(_) => return StatusCode::NO_CONTENT.into_response(),
        }
    } else {
        match fresh_list(&app.store, &app.prs).await {
            Ok(text) => text,
            Err(e) => return err(StatusCode::BAD_GATEWAY, e),
        }
    };
    ([(header::CONTENT_TYPE, "application/json")], text).into_response()
}

async fn list_runs(State(app): State<Shared>) -> Json<Value> {
    Json(app.store.list())
}

async fn overnight_status(State(app): State<Shared>) -> Json<Value> {
    Json(app.overnight.status())
}

async fn start_overnight(State(app): State<Shared>) -> Response {
    // Finish persisting the batch even if the initiating window or scheduled task goes away.
    match tokio::spawn(async move { app.overnight.start(&app.store, &app.prs).await }).await {
        Ok(Ok(status)) => Json(status).into_response(),
        Ok(Err(message)) => err(StatusCode::CONFLICT, message),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "Starting the review batch failed"),
    }
}

async fn stop_overnight(State(app): State<Shared>) -> Json<Value> {
    app.overnight.stop();
    app.store.finish_preparation().await;
    Json(app.overnight.status())
}

async fn auto_status(State(app): State<Shared>) -> Json<Value> {
    Json(app.auto.status())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AutoSettingsReq {
    enabled: Option<bool>,
    session_limit: Option<i64>,
    weekly_limit: Option<i64>,
}

/// Turns the automatic Thermo & approve on or off, or changes the usage limits it starts under.
async fn auto_settings(State(app): State<Shared>, Json(req): Json<AutoSettingsReq>) -> Response {
    let limits = auto_review::limit(req.session_limit).and_then(|s| auto_review::limit(req.weekly_limit).map(|w| (s, w)));
    let (session, weekly) = match limits {
        Ok(limits) => limits,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    match app.auto.configure(req.enabled, session, weekly) {
        Ok(status) => Json(status).into_response(),
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkippedReq {
    #[serde(default)]
    skipped: BTreeMap<String, String>,
    #[serde(default)]
    unskipped: BTreeMap<String, String>,
    /// `skipped` is the page's whole map, as it sends when it loads.
    #[serde(default)]
    complete: bool,
}

/// Each page keeps Skip in its own storage and sends its changes here, where the automatic run reads them. The
/// server merges them, so one page never drops another page's choices.
async fn auto_skipped(State(app): State<Shared>, Json(req): Json<SkippedReq>) -> Response {
    if let Some(why) = auto_review::skips_refusal(&req.skipped, &req.unskipped) {
        return err(StatusCode::BAD_REQUEST, why);
    }
    match app.auto.take_skips(req.skipped, req.unskipped, req.complete) {
        Ok(status) => Json(status).into_response(),
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActionReq {
    action: PrAction,
    url: String,
    /// The head commit the page showed; a merge is refused by GitHub if the PR moved since.
    #[serde(default)]
    head_sha: Option<String>,
}

async fn pr_action(State(app): State<Shared>, Json(req): Json<ActionReq>) -> Response {
    if !is_pr_url(&req.url) {
        return err(StatusCode::BAD_REQUEST, "Not a pull request URL");
    }
    // An admin merge skips branch protection, so the server checks the PR as GitHub has it, not as the page saw it.
    if req.action == PrAction::AdminMerge {
        match app.prs.open_pr(&req.url).await {
            Ok(Some(pr)) => {
                if let Some(why) = pr.admin_merge_refusal() {
                    return err(StatusCode::CONFLICT, why);
                }
            }
            Ok(None) => return err(StatusCode::NOT_FOUND, "That PR is no longer open"),
            Err(e) => return err(StatusCode::BAD_GATEWAY, e),
        }
    }
    let args = match req.action.gh_args(&req.url, req.head_sha.as_deref()) {
        Ok(args) => args,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let out = sh("gh", &args, Duration::from_secs(120)).await;
    let msg = first_line(if out.stdout.trim().is_empty() { &out.stderr } else { &out.stdout });
    if out.code == 0 { Json(json!({ "ok": true, "output": msg })).into_response() } else { err(StatusCode::UNPROCESSABLE_ENTITY, msg) }
}

/// Starts a run. The PR comes from GitHub as it is now (at most a minute old), never from the page,
/// so the checkout, the branch and the prompt match the real PR.
async fn create_run(State(app): State<Shared>, Json(req): Json<NewRun>) -> Response {
    let NewRun { kind, url, note } = req;
    if kind.is_overview() {
        let snap = match app.prs.recent().await {
            Ok(snap) => snap,
            Err(e) => return err(StatusCode::BAD_GATEWAY, e),
        };
        return app.store.create_overview(kind, overview::prompt(kind, &snap, &app.store)).map(Json).into_response();
    }
    let Some(url) = url.filter(|u| is_pr_url(u)) else { return err(StatusCode::BAD_REQUEST, "A pull request URL is required") };
    let pr = match app.prs.open_pr(&url).await {
        Ok(Some(pr)) => pr,
        Ok(None) => return err(StatusCode::NOT_FOUND, "That PR is no longer open"),
        Err(e) => return err(StatusCode::BAD_GATEWAY, e),
    };
    // Setting up the worktree runs git in your repo. It runs to the end even when the page goes away, so a
    // dropped request never kills git halfway through and leaves a lock file behind.
    let store = app.store.clone();
    match tokio::spawn(async move { store.create_pr(kind, pr, note).await }).await {
        Ok(result) => result.map(Json).into_response(),
        Err(_) => err(StatusCode::INTERNAL_SERVER_ERROR, "Starting the run crashed"),
    }
}

/// How each repo you have a PR in releases: its method, latest tag, the next one and what is unreleased.
/// Someone else's PR you may merge, the normal way or by admin merge, brings its repo in too.
async fn release_plans(State(app): State<Shared>) -> Response {
    let snap = match app.prs.recent().await {
        Ok(snap) => snap,
        Err(e) => return err(StatusCode::BAD_GATEWAY, e),
    };
    let theirs = snap.others.iter().filter(|p| (p.can_write && p.merge_lane == Lane::Ready) || p.admin_mergeable);
    let repos: BTreeSet<String> = snap.mine.iter().chain(theirs).map(|p| p.repo.clone()).collect();
    Json(app.releases.plans(repos.into_iter().collect()).await).into_response()
}

#[derive(Deserialize)]
struct ReleaseReq {
    repo: String,
}

/// Starts a release of one repo and answers at once; the page follows it with GET. The repo need not have an
/// open PR: the page releases right after merging the last one.
async fn release_repo(State(app): State<Shared>, Json(req): Json<ReleaseReq>) -> Response {
    if !release::is_repo(&req.repo) {
        return err(StatusCode::BAD_REQUEST, "Not a repository name");
    }
    match app.releases.start(&req.repo) {
        Ok(()) => (StatusCode::ACCEPTED, Json(json!({ "ok": true }))).into_response(),
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

/// Where the latest release of one repo stands: running and what it waits for, done, or failed and why.
async fn release_status(State(app): State<Shared>, Query(req): Query<ReleaseReq>) -> Response {
    match app.releases.status(&req.repo) {
        Some(status) => Json(status).into_response(),
        None => err(StatusCode::NOT_FOUND, "No release of this repo has run since PR Inbox started"),
    }
}

async fn get_run(State(app): State<Shared>, Path(id): Path<String>) -> Response {
    app.store.get(&id).map(Json).into_response()
}

#[derive(Deserialize, Default)]
struct ReplyReq {
    #[serde(default)]
    text: String,
}

async fn run_verb(State(app): State<Shared>, Path((id, verb)): Path<(String, String)>, body: Option<Json<ReplyReq>>) -> Response {
    let store = &app.store;
    match verb.as_str() {
        "stop" => store.stop(&id).map(Json).into_response(),
        "retry" => store.reply(&id, None).await.map(Json).into_response(),
        "reply" => store.reply(&id, Some(body.unwrap_or_default().0.text)).await.map(Json).into_response(),
        "dismiss" => store.dismiss(&id).map(|_| Json(json!({ "ok": true }))).into_response(),
        "terminal" => match store.takeover(&id) {
            Ok((cwd, session)) => done(open_terminal(&format!("cd {} && claude --resume {}", shq(&cwd), shq(&session))).await, "Opening Terminal"),
            Err(e) => e.into_response(),
        },
        _ => err(StatusCode::NOT_FOUND, "Not found"),
    }
}

async fn login(Path(tool): Path<String>) -> Response {
    let command = match tool.as_str() {
        "claude" => "claude auth login",
        "gh" => "gh auth login --web",
        _ => return err(StatusCode::NOT_FOUND, "Not found"),
    };
    done(open_terminal(command).await, "Opening Terminal")
}

#[derive(Deserialize)]
struct DetailReq {
    url: String,
    /// The head commit the page's list knows, for the panel's checks.
    #[serde(default)]
    sha: Option<String>,
}

/// owner/name and the number of a URL `is_pr_url` passed.
fn repo_and_number(url: &str) -> (String, u64) {
    let parts: Vec<&str> = url.trim_start_matches("https://github.com/").split('/').collect();
    (format!("{}/{}", parts[0], parts[1]), parts[3].parse().unwrap_or(0))
}

/// One PR in full for the side panel: description, reviews, comments, labels and checks.
async fn pr_detail(Query(req): Query<DetailReq>) -> Response {
    if !is_pr_url(&req.url) {
        return err(StatusCode::BAD_REQUEST, "Not a pull request URL");
    }
    let (repo, number) = repo_and_number(&req.url);
    match detail::fetch(&repo, number, req.sha.as_deref()).await {
        Ok(d) => Json(d).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}

/// Read-only lookup for a native deep link, including PRs outside the viewer's inbox.
async fn pr_summary(Query(req): Query<DetailReq>) -> Response {
    let url = match crate::deep_link::normalize_pr_url(&req.url) {
        Ok(url) => url,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    match crate::github::fetch_linked_pr(&url).await {
        Ok(pr) => Json(pr).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}

/// The panel's Code tab: every changed file with its diff.
async fn pr_files(Query(req): Query<DetailReq>) -> Response {
    if !is_pr_url(&req.url) {
        return err(StatusCode::BAD_REQUEST, "Not a pull request URL");
    }
    let (repo, number) = repo_and_number(&req.url);
    match detail::files(&repo, number).await {
        Ok(files) => Json(files).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct PeopleReq {
    repo: String,
}

/// Who the reviewer picker offers for a repo.
async fn people(Query(req): Query<PeopleReq>) -> Response {
    if !release::is_repo(&req.repo) {
        return err(StatusCode::BAD_REQUEST, "Not a repository name");
    }
    match detail::people(&req.repo).await {
        Ok(people) => Json(people).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct CommentReq {
    url: String,
    body: String,
}

/// Posts a comment on the PR from your account.
async fn pr_comment(Json(req): Json<CommentReq>) -> Response {
    if !is_pr_url(&req.url) {
        return err(StatusCode::BAD_REQUEST, "Not a pull request URL");
    }
    if req.body.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "The comment is empty");
    }
    done(sh("gh", &["pr", "comment", &req.url, "--body", &req.body], Duration::from_secs(60)).await, "Commenting")
}

#[derive(Deserialize)]
struct ReviewerReq {
    url: String,
    login: String,
}

/// Asks someone to review the PR.
async fn pr_reviewer(Json(req): Json<ReviewerReq>) -> Response {
    if !is_pr_url(&req.url) {
        return err(StatusCode::BAD_REQUEST, "Not a pull request URL");
    }
    if !detail::is_login(&req.login) {
        return err(StatusCode::BAD_REQUEST, "Not a GitHub user name");
    }
    done(sh("gh", &["pr", "edit", &req.url, "--add-reviewer", &req.login], Duration::from_secs(60)).await, "Asking for a review")
}

/// Opens Terminal in your clone of the PR's repo and checks the PR out there with gh.
async fn pr_checkout(Json(req): Json<DetailReq>) -> Response {
    if !is_pr_url(&req.url) {
        return err(StatusCode::BAD_REQUEST, "Not a pull request URL");
    }
    let (repo, number) = repo_and_number(&req.url);
    let clone = crate::util::checkouts_dir().join(repo.rsplit('/').next().unwrap_or_default());
    if !clone.join(".git").exists() {
        return err(StatusCode::NOT_FOUND, format!("No clone of {repo} at {}", clone.display()));
    }
    let command = format!("cd {} && gh pr checkout {number}", shq(&clone.to_string_lossy()));
    done(open_terminal(&command).await, "Opening Terminal")
}

/// A picture from a repo, for a PR description: owner/repo/ref/path, fetched with your token so a private
/// repo's screenshots show. It sits outside /api/ because an <img> cannot send the PR Inbox header; it only
/// returns images, so another site gains nothing it could read.
async fn repo_image(Path(path): Path<String>) -> Response {
    let ext = path.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return err(StatusCode::BAD_REQUEST, "Only png, jpg, gif and webp images"),
    };
    if !detail::is_raw_path(&path) {
        return err(StatusCode::BAD_REQUEST, "Not a repository file");
    }
    match detail::image(&path).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "private, max-age=3600")], bytes).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct OpenReq {
    url: String,
}

/// Links inside the app window open in your default browser.
async fn open_url(Json(req): Json<OpenReq>) -> Response {
    if !req.url.starts_with("https://") {
        return err(StatusCode::BAD_REQUEST, "Only https links open from here");
    }
    done(sh("open", &[&req.url], Duration::from_secs(10)).await, "Opening the link")
}

pub fn router(store: Arc<Store>, prs: Arc<Cache>, overnight: Arc<overnight::Batch>, auto: Arc<AutoReview>, port: u16) -> Router {
    let app = Arc::new(App { store, prs, overnight, auto, releases: Arc::new(Releases::default()), port });
    Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/api/health", get(health))
        .route("/api/prs", get(list_prs))
        .route("/api/runs", get(list_runs).post(create_run))
        .route("/api/overnight", get(overnight_status))
        .route("/api/overnight/start", post(start_overnight))
        .route("/api/overnight/stop", post(stop_overnight))
        .route("/api/auto-review", get(auto_status))
        .route("/api/auto-review/settings", post(auto_settings))
        .route("/api/auto-review/skipped", post(auto_skipped))
        .route("/api/runs/{id}", get(get_run))
        .route("/api/runs/{id}/{verb}", post(run_verb))
        .route("/api/pr-action", post(pr_action))
        .route("/api/pr-detail", get(pr_detail))
        .route("/api/pr-summary", get(pr_summary))
        .route("/api/pr-files", get(pr_files))
        .route("/api/people", get(people))
        .route("/api/pr-comment", post(pr_comment))
        .route("/api/pr-reviewer", post(pr_reviewer))
        .route("/api/pr-checkout", post(pr_checkout))
        .route("/img/{*path}", get(repo_image))
        .route("/api/releases", get(release_plans))
        .route("/api/release", get(release_status).post(release_repo))
        .route("/api/login/{tool}", post(login))
        .route("/api/open", post(open_url))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_summary_link_is_validated_before_contacting_github() {
        for url in ["https://evil.test/o/r/pull/7", "https://github.com/o/r/pull/0", "file:///etc/passwd", "pr-inbox://merge"] {
            assert_eq!(pr_summary(Query(DetailReq { url: url.into(), sha: None })).await.status(), StatusCode::BAD_REQUEST);
        }
    }

    /// A path, its headers, and the refusal expected.
    type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], Option<&'a str>);

    #[test]
    fn only_requests_addressed_to_this_server_get_through() {
        let ok = ("host", "localhost:4477");
        let cases: [Case; 11] = [
            ("/", &[ok], None),
            ("/", &[("host", "127.0.0.1:4477")], None),
            ("/", &[("host", "evil.com")], Some("Wrong host")),
            ("/", &[("host", "localhost")], Some("Wrong host")),
            ("/", &[("host", "localhost:4478")], Some("Wrong host")),
            ("/", &[], Some("Wrong host")),
            ("/api/prs", &[ok], Some("Missing the PR Inbox header")),
            ("/api/prs", &[ok, ("x-pr-inbox", "1")], None),
            ("/", &[ok, ("origin", "http://evil.com")], Some("Wrong origin")),
            ("/", &[ok, ("origin", "http://localhost:4477")], None),
            ("/api/prs", &[ok, ("x-pr-inbox", "1"), ("origin", "http://localhost:4477")], None),
        ];
        for (path, headers, want) in cases {
            let mut req = axum::http::Request::builder().uri(path);
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            let req = req.body(axum::body::Body::empty()).unwrap();
            assert_eq!(refused(&req, 4477), want, "{path} {headers:?}");
        }
    }
}
