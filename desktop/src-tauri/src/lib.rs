//! The Tauri app's backend: spor's core (`spor::git`, `spor::tasks`,
//! `spor::agent`, `spor::github`, `spor::graph`, `spor::askpass`) exposed as
//! commands, one module per section of the app. Commands stay thin: the work is in the
//! core, and these only turn it into JSON and record what Undo needs.

mod agents;
mod automations;
mod cache;
mod changes;
mod github;
mod history;
mod inbox;
mod undo;
mod updates;
mod watch;
mod work;

use serde::Serialize;
use spor::agent::AgentKind;
use spor::git::Repo;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Default)]
pub(crate) struct App {
    repo: Mutex<Option<Repo>>,
    undo: undo::Stack,
    /// Credential prompts from git and ssh waiting for the user, by id.
    /// Dropping one answers Cancel, so they're kept until answered.
    asks: Mutex<(u64, std::collections::BTreeMap<u64, spor::askpass::Request>)>,
    /// The open repository's watcher, sending the UI its changes.
    watch: Mutex<Option<watch::Watch>>,
    /// What GitHub said, per repository and host, shared by the sections.
    github: cache::Github,
}

impl App {
    pub(crate) fn repo(&self) -> Result<Repo, String> {
        self.repo
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "Open a repository first".to_string())
    }
}

#[derive(Serialize)]
struct RepoInfo {
    root: String,
    name: String,
    branch: Option<String>,
    branches: Vec<String>,
    default_base: Option<String>,
    /// Where new tasks start unless another branch is picked: origin's
    /// copy of the default branch (`origin/main`) when there is one.
    default_start: Option<String>,
    /// The agents spor knows that are installed (on the PATH), by id.
    installed: Vec<&'static str>,
}

fn repo_info(repo: &Repo) -> RepoInfo {
    let mut branches: Vec<String> = repo
        .list_branches()
        .unwrap_or_default()
        .into_iter()
        .filter(|b| !b.is_remote && !b.name.starts_with("agent/"))
        .map(|b| b.name)
        .collect();
    branches.sort();
    RepoInfo {
        root: repo.root().display().to_string(),
        name: repo
            .root()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        branch: repo.tracking().ok().and_then(|t| t.branch),
        branches,
        default_base: repo.default_base_branch(),
        default_start: repo.default_start(),
        installed: AgentKind::KNOWN
            .iter()
            .filter(|k| spor::agent::missing(k).is_none())
            .map(AgentKind::id)
            .collect(),
    }
}

#[tauri::command(async)]
fn current_repo(app: State<App>) -> Option<RepoInfo> {
    app.repo.lock().unwrap().as_ref().map(repo_info)
}

#[tauri::command(async)]
fn open_repo(handle: AppHandle, app: State<App>, path: String) -> Result<RepoInfo, String> {
    let path = expand_home(path.trim());
    let repo = Repo::discover(&path).map_err(|e| first_line(&e))?;
    let info = repo_info(&repo);
    watch_repo(&handle, &repo);
    tidy(&repo);
    *app.repo.lock().unwrap() = Some(repo);
    app.undo.clear();
    Ok(info)
}

/// Opening a repository starts with nothing to undo, so the run checkpoints
/// of tasks that are done have outlived their undo window (#41).
fn tidy(repo: &Repo) {
    let repo = repo.clone();
    std::thread::spawn(move || {
        if let Ok(tasks) = spor::tasks::Tasks::open(&repo) {
            tasks.clean_up();
        }
    });
}

/// A notification from the operating system, for when the window is in
/// the background (an agent needs you, #41).
#[tauri::command]
fn notify_os(handle: AppHandle, title: String, body: String) -> Result<(), String> {
    use tauri_plugin_notification::NotificationExt as _;
    handle
        .notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|e| e.to_string())
}

/// Send the UI an event when `repo` changes (see `watch`), in place of the
/// last repository's watcher. Without one the UI's slow poll still works.
fn watch_repo(handle: &AppHandle, repo: &Repo) {
    let app = handle.state::<App>();
    let mut current = app.watch.lock().unwrap();
    *current = None;
    let to = handle.clone();
    let root = repo.root().to_path_buf();
    match watch::start(repo, move |change| {
        if change == watch::Change::Refs {
            // A fetch or a push: what GitHub says may have changed too.
            to.state::<App>().github.touch(&root);
        }
        let _ = to.emit(change.event(), ());
        if change.touches_work() {
            let _ = to.emit("work-changed", ());
        }
    }) {
        Ok(w) => *current = Some(w),
        Err(e) => eprintln!("spor: {e}"),
    }
}

/// What the window chrome shows about the repository, and fingerprints the
/// sections compare to know when to reload: `refs` changes when any branch,
/// tag or HEAD moves; `index` when anything is staged, committed or checked
/// out. Reloaded when the watcher says refs or the index changed.
#[derive(Serialize)]
struct RepoState {
    branch: Option<String>,
    upstream: Option<String>,
    ahead: usize,
    behind: usize,
    /// Diverged because the branch was rewritten (amended, rebased) after
    /// it was pushed: force-push, don't pull.
    rewritten: bool,
    /// No upstream, but the remote has a branch by this name (`origin/x`):
    /// Pull links them.
    unlinked: Option<String>,
    /// The remote a push goes to, None without one.
    remote: Option<String>,
    /// "merge", "rebase", "cherrypick" or "revert" while one is stopped.
    operation: Option<String>,
    conflicts: Vec<String>,
    refs: String,
    index: String,
    undo: Option<String>,
}

#[tauri::command(async)]
fn repo_state(app: State<App>) -> Result<RepoState, String> {
    let repo = app.repo()?;
    let tracking = repo.tracking()?;
    let operation = repo.operation();
    let git = |args: &[&str]| -> String {
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo.root())
            .args(args)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    };
    let refs = fingerprint(&(
        git(&["for-each-ref", "--format=%(refname) %(objectname)"]),
        git(&["rev-parse", "HEAD"]),
        tracking.branch.clone(),
    ));
    // The worktree's own git dir: a linked worktree keeps its index there.
    let git_dir = PathBuf::from(git(&["rev-parse", "--absolute-git-dir"]).trim());
    let index_mtime = std::fs::metadata(git_dir.join("index"))
        .and_then(|m| m.modified())
        .ok();
    let rewritten = match (&tracking.branch, &tracking.upstream) {
        (Some(b), Some(up)) if tracking.ahead > 0 && tracking.behind > 0 => {
            repo.rewrote_upstream(b, up)
        }
        _ => false,
    };
    let unlinked = match (&tracking.branch, &tracking.upstream) {
        (Some(b), None) => repo.unlinked_remote_branch(b),
        _ => None,
    };
    let remote = tracking.branch.as_deref().and_then(|b| repo.push_remote(b));
    Ok(RepoState {
        rewritten,
        unlinked,
        remote,
        branch: tracking.branch,
        upstream: tracking.upstream,
        ahead: tracking.ahead,
        behind: tracking.behind,
        operation: operation.map(|o| format!("{o:?}").to_lowercase()),
        conflicts: if operation.is_some() {
            repo.conflicts().unwrap_or_default()
        } else {
            Vec::new()
        },
        index: fingerprint(&(index_mtime, &refs)),
        refs,
        undo: app.undo.peek(),
    })
}

#[tauri::command(async)]
fn undo(app: State<App>) -> Result<String, String> {
    let repo = app.repo()?;
    app.undo.pop(&repo)
}

/// Open a web page (a PR or a run on GitHub) in the default browser. Only
/// https links: the page can't use this to start other programs.
#[tauri::command(async)]
fn open_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("Only https links can be opened".into());
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(&url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Couldn't open the link: {e}"))
}

#[derive(Serialize)]
struct Credential {
    id: u64,
    prompt: String,
    /// Typed hidden (a passphrase or password, not a username).
    secret: bool,
    /// ssh asking yes/no whether to trust a host it hasn't seen.
    confirm: bool,
}

/// The oldest credential prompt from a fetch, pull or push that's waiting
/// for the user, if any. The window asks when the `askpass` event says one
/// arrived, and after answering one.
#[tauri::command(async)]
fn askpass_pending(app: State<App>) -> Option<Credential> {
    let mut asks = app.asks.lock().unwrap();
    while let Some(request) = spor::askpass::next_request() {
        asks.0 += 1;
        let id = asks.0;
        asks.1.insert(id, request);
    }
    asks.1.iter().next().map(|(id, r)| Credential {
        id: *id,
        prompt: r.prompt.clone(),
        secret: r.is_secret(),
        confirm: r.is_confirmation(),
    })
}

/// Answer a credential prompt; `None` cancels it.
#[tauri::command(async)]
fn askpass_answer(app: State<App>, id: u64, answer: Option<String>) {
    if let Some(request) = app.asks.lock().unwrap().1.remove(&id) {
        request.answer(answer);
    }
}

#[derive(Serialize)]
struct LegacyWorkspace {
    name: String,
    color: usize,
    repos: Vec<String>,
    last: Option<String>,
}

#[derive(Serialize)]
struct LegacyWorkspaces {
    list: Vec<LegacyWorkspace>,
    active: usize,
}

/// The old native app's (GPUI) workspaces, from its `workspaces` file in
/// the config directory, so switching apps keeps them. Folders that are
/// gone are left out. `None` when there's no file.
#[tauri::command(async)]
fn legacy_workspaces() -> Option<LegacyWorkspaces> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let base = if cfg!(target_os = "macos") {
        home.map(|h| h.join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.map(|h| h.join(".config")))
    }?;
    let text = std::fs::read_to_string(base.join("spor").join("workspaces")).ok()?;
    let exists = |p: &str| std::path::Path::new(p).is_dir();
    let mut list: Vec<LegacyWorkspace> = Vec::new();
    let mut active = 0;
    for line in text.lines() {
        let mut fields = line.split('\t');
        match (fields.next(), fields.next()) {
            (Some("active"), Some(n)) => active = n.parse().unwrap_or(0),
            (Some("workspace"), Some(name)) => {
                let color = fields.next().and_then(|c| c.parse().ok());
                list.push(LegacyWorkspace {
                    name: name.to_string(),
                    color: color.unwrap_or(list.len()),
                    repos: Vec::new(),
                    last: None,
                });
            }
            (Some("repo"), Some(path)) if exists(path) => {
                if let Some(ws) = list.last_mut() {
                    ws.repos.push(path.to_string());
                }
            }
            (Some("last"), Some(path)) if exists(path) => {
                if let Some(ws) = list.last_mut() {
                    ws.last = Some(path.to_string());
                }
            }
            _ => {}
        }
    }
    if list.is_empty() {
        return None;
    }
    active = active.min(list.len() - 1);
    Some(LegacyWorkspaces { list, active })
}

#[derive(Serialize)]
struct RepoHead {
    path: String,
    /// The folder is a repository (it may have moved or been deleted).
    exists: bool,
    branch: Option<String>,
    ahead: usize,
    behind: usize,
    /// Changed files, staged or not.
    changes: usize,
}

/// A line about each repository for the workspace's list: its branch, how
/// far it is from its upstream, and how many files it has changed. Local
/// only (no fetching), so it's quick.
#[tauri::command(async)]
fn repo_heads(paths: Vec<String>) -> Vec<RepoHead> {
    paths
        .into_iter()
        .map(|path| match Repo::discover(std::path::Path::new(&path)) {
            Ok(repo) => {
                let t = repo.tracking().unwrap_or_default();
                let changes = repo
                    .status()
                    .map(|s| {
                        s.iter()
                            .map(|e| e.path.as_str())
                            .collect::<std::collections::HashSet<_>>()
                            .len()
                    })
                    .unwrap_or(0);
                RepoHead {
                    path,
                    exists: true,
                    branch: t.branch,
                    ahead: t.ahead,
                    behind: t.behind,
                    changes,
                }
            }
            Err(_) => RepoHead {
                path,
                exists: false,
                branch: None,
                ahead: 0,
                behind: 0,
                changes: 0,
            },
        })
        .collect()
}

fn fingerprint(value: &impl Hash) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut h);
    format!("{:x}", h.finish())
}

pub(crate) fn first_line(s: &str) -> String {
    s.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .trim_start_matches("error: ")
        .trim_start_matches("fatal: ")
        .to_string()
}

fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    }
}

/// An enum's variant name as the UI spells it: `ChangesRequested` →
/// `changesrequested`.
pub(crate) fn name_of(value: &impl std::fmt::Debug) -> String {
    format!("{value:?}").to_lowercase()
}

pub fn run() {
    // Started from the Dock or Finder, macOS gives the app a bare PATH that
    // hides gh, claude and Homebrew's git; take the login shell's instead.
    // First, before any threads.
    spor::env::fix_path();
    // Claude Code runs under this same executable as its host, so agents
    // can ask before acting and be steered (spor::host, #20).
    if let Ok(me) = std::env::current_exe() {
        spor::host::set_program(me);
    }
    let app = App::default();
    // The repository to open: the first argument, else $SPOR_REPO, else the
    // current directory if it's in one.
    let start = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("SPOR_REPO").ok())
        .map(|p| expand_home(&p))
        .or_else(|| std::env::current_dir().ok());
    if let Some(repo) = start.and_then(|p| Repo::discover(&p).ok()) {
        tidy(&repo);
        *app.repo.lock().unwrap() = Some(repo);
    }
    let mut builder = tauri::Builder::default().plugin(tauri_plugin_notification::init());
    if let Some(updater) = updates::plugin() {
        builder = builder.plugin(updater);
    }
    builder
        .manage(app)
        .setup(|tauri| {
            let handle = tauri.handle();
            // A passphrase or password prompt from git or ssh: the window
            // asks for it (`askpass_pending`) when told, instead of polling.
            let to = handle.clone();
            spor::askpass::on_request(move || {
                let _ = to.emit("askpass", ());
            });
            let repo = handle.state::<App>().repo.lock().unwrap().clone();
            if let Some(repo) = repo {
                watch_repo(handle, &repo);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            current_repo,
            updates::update_check,
            updates::update_install,
            automations::automations,
            automations::automations_tick,
            automations::automation_enable,
            automations::automation_run,
            open_repo,
            repo_state,
            undo,
            open_url,
            notify_os,
            askpass_pending,
            askpass_answer,
            legacy_workspaces,
            repo_heads,
            agents::debrief_task,
            inbox::inbox_tasks,
            inbox::inbox_github,
            agents::list_tasks,
            agents::task_detail,
            agents::task_patch,
            agents::create_task,
            agents::hand_to_agent,
            agents::send_to_agent,
            agents::stop_agent,
            agents::land_task,
            agents::discard_task,
            agents::open_folder,
            agents::run_patch,
            agents::undo_run,
            agents::answer_ask,
            agents::answer_questions,
            agents::approve_plan,
            agents::set_mode,
            agents::steer,
            agents::attach_image,
            agents::skip_setup,
            agents::rerun_setup,
            agents::queue_follow_up,
            agents::unqueue,
            agents::send_queued,
            agents::clean_up_tasks,
            agents::suggest_rules,
            agents::get_max_agents,
            agents::set_max_agents,
            agents::start_waiting,
            agents::search_transcripts,
            agents::add_rule,
            agents::decline_rule,
            agents::create_issue_task,
            agents::publish_task,
            agents::push_task,
            agents::task_pulls,
            agents::review_feedback,
            agents::check_feedback,
            agents::close_task,
            agents::settle_task,
            history::graph,
            history::search_commits,
            history::commit_detail,
            history::branches,
            history::checkout,
            history::create_branch,
            history::delete_branch,
            history::cherry_pick,
            history::revert,
            history::merge_branch,
            history::rename_branch,
            history::delete_remote_branch,
            history::rebase_onto,
            history::reset_to,
            history::checkout_commit,
            history::tags,
            history::create_tag,
            history::delete_tag,
            history::push_tag,
            history::worktrees,
            history::remove_worktree,
            history::rewrite_plan,
            history::rewrite,
            history::pr_badges,
            history::pull_request_url,
            history::blame,
            history::merge_into,
            history::pull_request_between,
            changes::status,
            changes::file_diff,
            changes::stage,
            changes::unstage,
            changes::stage_lines,
            changes::discard,
            changes::commit,
            changes::last_message,
            changes::sync,
            changes::push_branch,
            changes::stashes,
            changes::stash,
            changes::stash_pop,
            changes::stash_apply,
            changes::stash_drop,
            changes::skip_operation,
            changes::conflict_regions,
            changes::resolve_regions,
            changes::auto_fetch,
            changes::resolve,
            changes::continue_operation,
            changes::abort_operation,
            github::pulls,
            github::pull_detail,
            github::pull_diff,
            github::pull_action,
            github::runs,
            github::workflows,
            github::run_detail,
            github::run_action,
            github::job_log,
            github::job_feedback,
            github::issues,
            github::issue_detail,
            github::issue_action,
            work::work_branches,
            work::branch_patch,
            work::work_items,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Spor");
}
