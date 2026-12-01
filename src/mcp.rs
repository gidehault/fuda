//! Replies are short plain text to save agents' tokens.

use std::collections::HashSet;
use std::fmt::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use anyhow::Result;
use axum::http::request::Parts;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Extensions, Implementation,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::attachments;
use crate::home::Home;
use crate::images;
use crate::share::{self, Net};
use crate::store::{self, Error, Project, Store, Task, TaskPatch, short_time};

/// An old board has thousands of done tasks.
const DONE_LISTED: usize = 20;

macro_rules! instructions {
    ($whose:literal, $project:literal) => {
        concat!(
            "The user's kanban board, on ",
            $whose,
            " machine, for all their projects. Tasks look like api#12. ",
            $project,
            " Keep it current unasked: doing when you start a task, comments on what you did, review when you \
             finish or get stuck, url for a PR you opened. Move to review with update_task's comment saying how \
             to resume this session, and escalated if you need the user. Leave done and human tasks to the user. \
             Link files as [name](file:///path)."
        )
    };
}

const INSTRUCTIONS: &str =
    instructions!("this", "Without `project`, Fuda uses the project linked to this folder's git repo.");
const HTTP_INSTRUCTIONS: &str =
    instructions!("their", "Over HTTP Fuda can't see your folder, so pass `project` (see list_projects).");

const NO_PROJECTS: &str = "There are no projects yet. Create one with create_project.";

pub async fn serve(home: Home) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let (repos, remotes) = git_repos(&cwd);
    let images = home.images();
    let ctx = Ctx { home, cwd: Some(cwd), repos, remotes, images, host: Default::default() };
    let server = Kanzo { ctx: Arc::new(ctx), tool_router: Kanzo::tools() };
    serve_stdio(server).await
}

#[cfg(unix)]
use crate::stdio::serve as serve_stdio;

/// Windows can't replace a running program, so there an agent's `kanzo mcp` keeps its version.
#[cfg(not(unix))]
async fn serve_stdio(server: Kanzo) -> Result<()> {
    use rmcp::ServiceExt;
    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

/// `web::protect` checks Host and Origin, including when the board listens on the network,
/// so rmcp's localhost-only list is turned off.
pub fn http_service(home: Home, shutdown: CancellationToken) -> StreamableHttpService<Kanzo, LocalSessionManager> {
    let images = home.images();
    let ctx =
        Arc::new(Ctx { home, cwd: None, repos: Vec::new(), remotes: Vec::new(), images, host: Default::default() });
    let config = StreamableHttpServerConfig::default()
        .disable_allowed_hosts()
        .with_cancellation_token(shutdown)
        .with_max_request_body_bytes(images::MCP_BODY_LIMIT);
    // rmcp makes a server per session, and for some requests; the tool list is built once.
    let tool_router = Kanzo::tools();
    StreamableHttpService::new(
        move || Ok(Kanzo { ctx: ctx.clone(), tool_router: tool_router.clone() }),
        Default::default(),
        config,
    )
}

struct Ctx {
    home: Home,
    cwd: Option<PathBuf>,
    repos: Vec<String>,
    /// The git remote of each of `repos`, when this process saw the folder itself.
    remotes: Vec<String>,
    images: PathBuf,
    host: tokio::sync::Mutex<Option<share::Upstream>>,
}

impl Ctx {
    fn scope(&self, store: &Store, name: Option<&str>) -> store::Result<Option<Project>> {
        if name.is_some_and(|p| p.trim().eq_ignore_ascii_case("all")) {
            return Ok(None);
        }
        self.project(store, name).map(Some)
    }

    fn project(&self, store: &Store, name: Option<&str>) -> store::Result<Project> {
        if let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) {
            return store.find_project(name);
        }
        for repo in &self.repos {
            if let Some(p) = store.project_by_repo(repo)? {
                return Ok(p);
            }
        }
        let all = store.list_projects()?;
        let known: Vec<_> = all.iter().filter(|p| !p.out_of_sight()).map(|p| p.slug.as_str()).collect();
        // No project is linked to this repo, or it would be found above, even archived.
        if known.is_empty() && !all.is_empty() {
            // A new project gets this repo, so the next call finds it.
            let create = match self.repos.first() {
                Some(repo) => format!("create one with create_project and repo \"{repo}\""),
                None => "create one with create_project".to_string(),
            };
            return Err(Error::NotFound(format!(
                "Cannot tell the project: {}. Pass `project` with the slug of one you know, or {create}.",
                store::ALL_ARCHIVED
            )));
        }
        let known = known.join(", ");
        let msg = match (self.cwd.as_ref().map(|c| c.display()), self.repos.first(), known.is_empty()) {
            (_, None, true) => NO_PROJECTS.to_string(),
            (None, ..) => {
                format!("Pass `project` (one of: {known}); over HTTP Fuda cannot see which folder you work in.")
            }
            (Some(cwd), Some(repo), false) => format!(
                "No project is linked to {repo} (the git remote of {cwd}). Pass `project` (one of: {known}), \
                 link this repo to one with link_repo, or create a project for it with create_project and repo \"{repo}\"."
            ),
            (Some(cwd), Some(repo), true) => format!(
                "No project is linked to {repo} (the git remote of {cwd}), and there are no projects yet. \
                 Create one with create_project and repo \"{repo}\"."
            ),
            (Some(cwd), None, false) => {
                format!("Cannot tell the project: {cwd} has no git remote. Pass `project` (one of: {known}).")
            }
        };
        Err(Error::NotFound(msg))
    }

    /// The folder's remote for an owner/repo, so a repo linked by name keeps its host, like gitlab.com.
    fn remote(&self, repo: &str) -> String {
        let key = store::repo_from_url(repo);
        let at = self.repos.iter().position(|r| Some(r) == key.as_ref());
        match at.and_then(|i| self.remotes.get(i)) {
            Some(url) if store::host_from_url(repo).is_none() => url.clone(),
            _ => repo.to_string(),
        }
    }
}

fn reply(outcome: Result<String, String>) -> CallToolResult {
    match outcome {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(text) => CallToolResult::error(vec![ContentBlock::text(text)]),
    }
}

/// Clients on protocol 2026-07-28 name themselves on every request; older ones did once, in `initialize`.
fn caller(context: &RequestContext<RoleServer>) -> Option<Implementation> {
    match context.meta.protocol_version() {
        Some(_) => context.meta.client_info(),
        None => context.peer.peer_info().map(|p| p.client_info.clone()),
    }
}

/// What a comment from this client is signed with, when it has named itself.
fn client_name(context: &RequestContext<RoleServer>) -> Option<String> {
    caller(context).map(|i| i.name).filter(|n| !n.is_empty())
}

/// The folder's repos, and the remote each came from.
fn git_repos(dir: &std::path::Path) -> (Vec<String>, Vec<String>) {
    let Ok(text) = crate::home::output(Command::new("git").arg("-C").arg(dir).args(["remote", "-v"])) else {
        return Default::default();
    };
    // `origin` first, so it wins when several remotes are linked to different projects.
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_by_key(|l| !l.starts_with("origin\t"));
    let (mut repos, mut remotes) = (Vec::new(), Vec::new());
    for line in lines {
        if let Some(url) = line.split_whitespace().nth(1)
            && let Some(repo) = store::repo_from_url(url)
            && !repos.contains(&repo)
        {
            repos.push(repo);
            remotes.push(url.to_string());
        }
    }
    (repos, remotes)
}

#[derive(Clone)]
pub struct Kanzo {
    ctx: Arc<Ctx>,
    tool_router: ToolRouter<Self>,
}

/// Agents are told it is a string, which keeps the tool schemas short; a bare number is accepted too.
#[derive(Deserialize)]
#[serde(untagged)]
enum TaskKey {
    Number(i64),
    Text(String),
}

impl TaskKey {
    fn find(&self, store: &Store) -> store::Result<Task> {
        match self {
            TaskKey::Number(n) => store.get_task(*n),
            TaskKey::Text(s) => store.find_task(s),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct CreateProjectArgs {
    /// Short lowercase id, like api.
    slug: String,
    name: Option<String>,
    /// owner/repo.
    repo: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ListTasksArgs {
    /// Slug, or "all".
    project: Option<String>,
    /// One column, or "all". Done is left out by default.
    status: Option<String>,
    /// Words, or tag: status: project: title: description: url: comment: id: comments: images: created: updated:
    /// priority: is:human is:waiting has: no:, like tag:bug -status:done. Includes done.
    filter: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct TaskArgs {
    /// Like api#12.
    #[schemars(with = "String")]
    id: TaskKey,
}

#[derive(Deserialize, JsonSchema)]
struct GetTaskArgs {
    /// Like api#12.
    #[schemars(with = "String")]
    id: TaskKey,
    /// Also send its images, up to 5.
    with_images: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct GetImageArgs {
    /// Like 6fec521a01297ab5.png.
    file: String,
}

#[derive(Deserialize, JsonSchema)]
struct GetAttachmentArgs {
    /// Like 12, from get_task's Files.
    #[schemars(with = "i64")]
    id: TaskKey,
}

#[derive(Deserialize, JsonSchema)]
struct CreateTaskArgs {
    title: String,
    /// Markdown.
    description: Option<String>,
    /// Slug.
    project: Option<String>,
    /// Comma-separated.
    tags: Option<String>,
    /// Column; defaults to todo.
    status: Option<String>,
    /// For the user, not for agents.
    human: Option<bool>,
    /// P0 (highest) to P3.
    priority: Option<String>,
    /// Tasks it waits on, like api#12.
    waits_on: Option<String>,
    /// [{data: base64, mime}], or locally [{path}].
    #[schemars(with = "Option<Vec<serde_json::Value>>")]
    images: Option<Vec<images::Attached>>,
    /// [{data: base64, name}], or locally [{path}].
    #[schemars(with = "Option<Vec<serde_json::Value>>")]
    files: Option<Vec<attachments::Attached>>,
}

#[derive(Deserialize, JsonSchema)]
struct UpdateTaskArgs {
    /// Like api#12.
    #[schemars(with = "String")]
    id: TaskKey,
    title: Option<String>,
    /// Markdown.
    description: Option<String>,
    /// Column, like review.
    status: Option<String>,
    /// Slug to move it to.
    project: Option<String>,
    /// Comma-separated; "" clears.
    tags: Option<String>,
    /// For the user, not for agents.
    human: Option<bool>,
    /// P0 (highest) to P3; "" clears.
    priority: Option<String>,
    /// A link; "" clears.
    url: Option<String>,
    /// Tasks it waits on, like api#12; "" clears.
    waits_on: Option<String>,
    /// Saved with the change, or not at all; up to 16 KiB. To hand off: Completed, Remaining, Verified, Next step.
    comment: Option<String>,
    /// Asks the user to look; the task's next move clears it.
    escalated: Option<bool>,
    /// [{data: base64, mime}], or locally [{path}].
    #[schemars(with = "Option<Vec<serde_json::Value>>")]
    images: Option<Vec<images::Attached>>,
    /// [{data: base64, name}], or locally [{path}].
    #[schemars(with = "Option<Vec<serde_json::Value>>")]
    files: Option<Vec<attachments::Attached>>,
}

#[derive(Deserialize, JsonSchema)]
struct AddCommentArgs {
    /// Like api#12.
    #[schemars(with = "String")]
    id: TaskKey,
    /// Markdown.
    body: String,
    /// Defaults to your client's name.
    author: Option<String>,
    /// [{data: base64, mime}], or locally [{path}].
    #[schemars(with = "Option<Vec<serde_json::Value>>")]
    images: Option<Vec<images::Attached>>,
    /// [{data: base64, name}], or locally [{path}].
    #[schemars(with = "Option<Vec<serde_json::Value>>")]
    files: Option<Vec<attachments::Attached>>,
}

#[derive(Deserialize, JsonSchema)]
struct LinkRepoArgs {
    /// Slug.
    project: String,
    /// owner/repo.
    repo: String,
}

#[derive(Deserialize, JsonSchema)]
struct NextTaskArgs {
    /// Slug, or "all".
    project: Option<String>,
    /// As in list_tasks, like tag:bug.
    filter: Option<String>,
}

impl Kanzo {
    /// Drops rmcp's `$schema` line and the `null` of optional fields: agents read this list in
    /// every session, so each byte counts.
    fn tools() -> ToolRouter<Self> {
        let mut router = Self::tool_router();
        for route in router.map.values_mut() {
            let mut schema = (*route.attr.input_schema).clone();
            schema.remove("$schema");
            // Optional fields are typed `["string", "null"]`; leaving them out of
            // `required` already says they're optional.
            if let Some(serde_json::Value::Object(props)) = schema.get_mut("properties") {
                for prop in props.values_mut() {
                    if let Some(kind) = prop.get_mut("type")
                        && let Some(first) = kind.as_array().and_then(|k| k.first()).cloned()
                    {
                        *kind = first;
                    }
                }
            }
            route.attr.input_schema = Arc::new(schema);
        }
        router
    }
}

#[tool_router]
impl Kanzo {
    async fn run(&self, f: impl FnOnce(&Ctx, &Store) -> store::Result<String> + Send + 'static) -> CallToolResult {
        self.run_for(&Extensions::default(), f).await
    }

    async fn run_for(
        &self,
        ext: &Extensions,
        f: impl FnOnce(&Ctx, &Store) -> store::Result<String> + Send + 'static,
    ) -> CallToolResult {
        let header = |name| {
            let value = ext.get::<Parts>()?.headers.get(name)?;
            Some(String::from_utf8_lossy(value.as_bytes()).into_owned())
        };
        let ctx = match header(share::FOLDER_HEADER) {
            Some(folder) => Arc::new(Ctx {
                home: self.ctx.home.clone(),
                cwd: Some(folder.into()),
                repos: header(share::REPOS_HEADER)
                    .unwrap_or_default()
                    .split(',')
                    .filter(|r| !r.is_empty())
                    .map(String::from)
                    .collect(),
                remotes: Vec::new(),
                images: header(share::IMAGES_HEADER).map_or_else(|| self.ctx.images.clone(), PathBuf::from),
                host: Default::default(),
            }),
            None => self.ctx.clone(),
        };
        let outcome = tokio::task::spawn_blocking(move || {
            let store = ctx.home.store().map_err(|e| e.to_string())?;
            f(&ctx, &store).map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(format!("internal error: {e}")));
        reply(outcome)
    }

    #[tool(description = "List projects with their repos and open task counts.")]
    async fn list_projects(&self, ext: Extensions) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .run_for(&ext, |ctx, store| {
                let projects = store.list_projects()?;
                if projects.is_empty() {
                    return Ok(NO_PROJECTS.into());
                }
                // Over all projects, so an archived one that this repo is linked to is not skipped
                // for another that is: the row is marked only if that project is shown.
                let here = projects.iter().find(|p| p.repos.iter().any(|r| ctx.repos.contains(r)));
                // Archived projects with no open task are for the user; their slug still works.
                let (archived, shown): (Vec<_>, Vec<_>) = projects.iter().partition(|p| p.out_of_sight());
                let mut out = String::new();
                for p in &shown {
                    out.push_str(&p.slug);
                    if p.name != p.slug {
                        let _ = write!(out, " \"{}\"", p.name);
                    }
                    if !p.repos.is_empty() {
                        let _ = write!(out, " ({})", p.repos.join(", "));
                    }
                    let _ = write!(out, ": {} open of {}", p.open, p.total);
                    if here.is_some_and(|h| h.id == p.id) {
                        out.push_str(" <- current repo");
                    }
                    out.push('\n');
                }
                if !archived.is_empty() {
                    let _ = writeln!(out, "(+{} archived)", archived.len());
                }
                out.pop();
                if let Some(columns) = store.added_columns_line() {
                    let _ = write!(out, "\n{columns}");
                }
                Ok(out)
            })
            .await)
    }

    #[tool(description = "Create a project.")]
    async fn create_project(
        &self,
        Parameters(args): Parameters<CreateProjectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .run(move |ctx, store| {
                let repo = args.repo.map(|r| ctx.remote(&r));
                let p = store.create_project(&args.slug, args.name.as_deref().unwrap_or(""), repo.as_deref())?;
                let repo = p.repos.first().map(|r| format!(", linked to {r}")).unwrap_or_default();
                Ok(format!("Created project {} ({}){repo}.", p.slug, p.name))
            })
            .await)
    }

    #[tool(description = "Link another repo to a project.")]
    async fn link_repo(&self, Parameters(args): Parameters<LinkRepoArgs>) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .run(move |ctx, store| {
                let p = store.link_repo(&args.project, &ctx.remote(&args.repo))?;
                Ok(format!("Project {} is linked to {}.", p.slug, p.repos.join(", ")))
            })
            .await)
    }

    #[tool(description = "List tasks in board order.")]
    async fn list_tasks(
        &self,
        Parameters(args): Parameters<ListTasksArgs>,
        ext: Extensions,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .run_for(&ext, move |ctx, store| {
                let project = ctx.scope(store, args.project.as_deref())?;
                let status = args.status.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
                let only = match status.as_deref() {
                    Some("all") | None => None,
                    Some(s) => {
                        store.check_status(s)?;
                        Some(s)
                    }
                };
                let filter = args.filter.filter(|f| !f.trim().is_empty());
                let keep = match (&filter, &status) {
                    (Some(_), _) => None,
                    (None, None) => Some(0),
                    (None, Some(_)) => Some(DONE_LISTED),
                };
                let (mut tasks, hidden) = store.list_tasks_keeping_done(project.as_ref().map(|p| p.id), only, keep)?;
                if let Some(filter) = &filter {
                    let found: HashSet<i64> = store.search_for_agent(filter)?.into_iter().map(|t| t.id).collect();
                    tasks.retain(|t| found.contains(&t.id));
                }
                let done = store::DONE;
                let properties = store.hidden_properties()?;
                let mut out = String::new();
                let mut people = 0;
                for t in &tasks {
                    if t.human {
                        people += 1;
                    } else {
                        task_line(&mut out, t, &properties);
                        out.push('\n');
                    }
                }
                if out.is_empty() {
                    let scope = project.as_ref().map_or("any project", |p| p.slug.as_str());
                    let _ = writeln!(out, "No tasks in {scope}.");
                }
                if people > 0 && shown(&properties, "human") {
                    let _ = writeln!(
                        out,
                        "({people} human {} not shown: for the user, not for agents)",
                        store::tasks(people)
                    );
                }
                if hidden > 0 && status.is_none() {
                    let _ = writeln!(out, "({hidden} {done} not shown; pass status \"{done}\" or \"all\")");
                } else if hidden > 0 {
                    let _ = writeln!(out, "({hidden} older {done} not shown)");
                }
                out.pop();
                Ok(out)
            })
            .await)
    }

    #[tool(description = "Show a task with its comments and image paths.")]
    async fn get_task(
        &self,
        Parameters(args): Parameters<GetTaskArgs>,
        ext: Extensions,
    ) -> Result<CallToolResult, ErrorData> {
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let found = sent.clone();
        let mut result = self
            .run_for(&ext, move |ctx, store| {
                let task = args.id.find(store)?;
                if args.with_images == Some(true) && shown(&store.hidden_properties()?, "images") {
                    let mut seen = HashSet::new();
                    let files = store.list_images(task.id)?.into_iter().map(|i| i.file);
                    let files = files.filter(|f| seen.insert(f.clone())).collect();
                    *found.lock().unwrap() = images::contents(&ctx.home.images(), files);
                }
                task_detail(ctx, store, &task)
            })
            .await;
        if result.is_error != Some(true) {
            result.content.append(&mut sent.lock().unwrap());
        }
        Ok(result)
    }

    #[tool(description = "Show an image from get_task.")]
    async fn get_image(&self, Parameters(args): Parameters<GetImageArgs>) -> Result<CallToolResult, ErrorData> {
        let dir = self.ctx.home.images();
        let outcome = tokio::task::spawn_blocking(move || images::content(&dir, &args.file)).await;
        Ok(match outcome.unwrap_or_else(|e| Err(format!("internal error: {e}"))) {
            Ok(image) => CallToolResult::success(vec![image]),
            Err(text) => reply(Err(text)),
        })
    }

    #[tool(description = "Read a file from get_task.")]
    async fn get_attachment(
        &self,
        Parameters(args): Parameters<GetAttachmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let home = self.ctx.home.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let id = match args.id {
                TaskKey::Number(n) => Some(n),
                TaskKey::Text(s) => s.trim().trim_start_matches('#').parse().ok(),
            };
            let id = id.ok_or("Pass a file's id, like 12.")?;
            let store = home.store().map_err(|e| e.to_string())?;
            let attachment = store.attachment(id).map_err(|e| e.to_string())?;
            attachments::content(&home, &attachment)
        })
        .await;
        Ok(match outcome.unwrap_or_else(|e| Err(format!("internal error: {e}"))) {
            Ok(file) => CallToolResult::success(vec![file]),
            Err(text) => reply(Err(text)),
        })
    }

    #[tool(description = "Add a task, to todo unless you pass status.")]
    async fn create_task(
        &self,
        Parameters(args): Parameters<CreateTaskArgs>,
        ext: Extensions,
    ) -> Result<CallToolResult, ErrorData> {
        let local = self.ctx.cwd.is_some();
        Ok(self
            .run_for(&ext, move |ctx, store| {
                let CreateTaskArgs {
                    title,
                    description,
                    project,
                    tags,
                    status,
                    human,
                    priority,
                    waits_on,
                    images,
                    files: attach,
                } = args;
                let project = ctx.project(store, project.as_deref())?;
                let status = status.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
                let (files, attach) = attachments::save(&ctx.home, images.as_deref(), attach.as_deref(), local)?;
                let patch = TaskPatch { description, status, tags, human, priority, waits_on, ..Default::default() };
                let t = store.create_task_in(project.id, &title, patch)?;
                files.iter().try_for_each(|f| store.add_image(t.id, f).map(drop))?;
                attach.iter().try_for_each(|f| store.add_attachment(t.id, None, f).map(drop))?;
                let attached = images::attached(files.len()) + &attachments::attached(attach.len());
                Ok(format!("Created {} in {}: {}{}{attached}", t.key(), t.status, t.title, waits_note(store, &t)?))
            })
            .await)
    }

    #[tool(description = "Change the fields you pass.")]
    async fn update_task(
        &self,
        Parameters(args): Parameters<UpdateTaskArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let author = client_name(&context).unwrap_or_else(|| "agent".into());
        let local = self.ctx.cwd.is_some();
        Ok(self
            .run(move |ctx, store| {
                let before = args.id.find(store)?;
                let (files, attach) =
                    attachments::save(&ctx.home, args.images.as_deref(), args.files.as_deref(), local)?;
                let status = args.status.map(|s| s.trim().to_ascii_lowercase());
                let project = args.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
                let project_id = project.map(|p| store.find_project(p)).transpose()?.map(|p| p.id);
                // A comment that is present but empty or too long is refused, with the rest of the update.
                let comment = args.comment.as_deref().map(|body| store::NewComment { author: &author, body });
                let noted = comment.is_some();
                let after = store.update_task_with_comment(
                    before.id,
                    TaskPatch {
                        title: args.title,
                        description: args.description,
                        status,
                        tags: args.tags,
                        project_id,
                        human: args.human,
                        priority: args.priority,
                        url: args.url,
                        waits_on: args.waits_on,
                        escalated: args.escalated,
                    },
                    comment,
                )?;
                let was = if before.project != after.project { format!("{} -> ", before.key()) } else { String::new() };
                let moved = if before.status != after.status {
                    format!(", {} -> {}", before.status, after.status)
                } else {
                    String::new()
                };
                let mut out =
                    format!("Updated {was}{}{moved}: {}{}", after.key(), after.title, waits_note(store, &after)?);
                if noted {
                    let _ = write!(out, "\nComment added as {author}.");
                }
                files.iter().try_for_each(|f| store.add_image(after.id, f).map(drop))?;
                attach.iter().try_for_each(|f| store.add_attachment(after.id, None, f).map(drop))?;
                out.push_str(&images::attached(files.len()));
                out.push_str(&attachments::attached(attach.len()));
                Ok(out)
            })
            .await)
    }

    #[tool(description = "Comment on a task, like to report progress.")]
    async fn add_comment(
        &self,
        Parameters(args): Parameters<AddCommentArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let client = client_name(&context);
        let author = args.author.filter(|a| !a.trim().is_empty()).or(client).unwrap_or_else(|| "agent".into());
        let local = self.ctx.cwd.is_some();
        Ok(self
            .run(move |ctx, store| {
                let task = args.id.find(store)?;
                let (files, attach) =
                    attachments::save(&ctx.home, args.images.as_deref(), args.files.as_deref(), local)?;
                store.add_comment_with_files(task.id, &author, &args.body, &files, &attach)?;
                let attached = images::attached(files.len()) + &attachments::attached(attach.len());
                Ok(format!("Comment added to {} as {author}.{attached}", task.key()))
            })
            .await)
    }

    #[tool(description = "Take the top todo task, P0 first, move it to doing and show it.")]
    async fn next_task(
        &self,
        Parameters(args): Parameters<NextTaskArgs>,
        ext: Extensions,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .run_for(&ext, move |ctx, store| {
                let project = ctx.scope(store, args.project.as_deref())?;
                let id = project.as_ref().map(|p| p.id);
                let filter = args.filter.as_deref().unwrap_or("");
                match store.next_task_matching(id, filter)? {
                    Some(task) => Ok(format!("Moved to {}:\n{}", task.status, task_detail(ctx, store, &task)?)),
                    None => {
                        let waiting = store.waiting_in_todo(id, filter)?;
                        let scope = project.map_or("any project".into(), |p| p.slug);
                        Ok(match waiting {
                            0 => format!("Nothing in todo for {scope}."),
                            1 => format!("Nothing ready in todo for {scope}: 1 task waits on others."),
                            n => format!("Nothing ready in todo for {scope}: {n} tasks wait on others."),
                        })
                    }
                }
            })
            .await)
    }

    #[tool(description = "Delete a task with its comments and images. Can't be undone.")]
    async fn delete_task(&self, Parameters(args): Parameters<TaskArgs>) -> Result<CallToolResult, ErrorData> {
        Ok(self
            .run(move |ctx, store| {
                let task = args.id.find(store)?;
                let properties = store.hidden_properties()?;
                ctx.home.deleting_images(store, store::ImagesOf::Task(task.id), || store.delete_task(task.id))?;
                let count = if shown(&properties, "comments") { task.comments } else { 0 };
                let comments = match count {
                    0 => String::new(),
                    1 => " and its comment".into(),
                    n => format!(" and its {n} comments"),
                };
                Ok(format!("Deleted {}{comments}: {}", task.key(), task.title))
            })
            .await)
    }
}

// Serve the router built once in `tools()`; by default the macro builds a new,
// untrimmed one for every request.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for Kanzo {
    /// Checked on every call, so agents already running switch boards when this computer joins or leaves.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Over HTTP, the board itself sends calls on when it joined another.
        if let Some(cwd) = &self.ctx.cwd
            && let Net::Joined(host) = Net::load(&self.ctx.home)
        {
            let mut upstream = self.ctx.host.lock().await;
            if upstream.as_ref().is_none_or(|u| u.host() != host) {
                *upstream = Some(share::Upstream::new(host, cwd, &self.ctx.repos, &self.ctx.images));
            }
            let client = share::handshake(context.peer.peer_info().as_deref(), &context.meta);
            let upstream = upstream.as_mut().expect("set above");
            let mut args = request.arguments;
            // Reads files, like the store work tools do on blocking threads.
            let inlined = tokio::task::spawn_blocking(move || {
                let mut used = 0;
                images::inline_paths(args.as_mut(), &mut used)?;
                attachments::inline_paths(args.as_mut(), &mut used).map(|()| args)
            });
            let args = match inlined.await.unwrap_or_else(|e| Err(format!("internal error: {e}"))) {
                Ok(args) => args,
                Err(e) => return Ok(reply(Err(e)).into()),
            };
            return Ok(match upstream.call(client, &request.name, args).await {
                Ok((text, images)) => {
                    let mut result = reply(Ok(text));
                    result.content.extend(images);
                    result
                }
                Err(text) => reply(Err(text)),
            }
            .into());
        }
        self.tool_router.call(ToolCallContext::new(self, request, context)).await
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().enable_tool_list_changed().build())
            .with_server_info(Implementation::new("fuda", env!("CARGO_PKG_VERSION")))
            .with_instructions(if self.ctx.cwd.is_some() { INSTRUCTIONS } else { HTTP_INSTRUCTIONS })
    }
}

fn shown(hidden: &[String], property: &str) -> bool {
    !hidden.iter().any(|p| p == property)
}

fn task_line(out: &mut String, t: &Task, hidden: &[String]) {
    let _ = write!(out, "{} [{}] ", t.key(), t.status);
    if let Some(p) = t.priority.filter(|_| shown(hidden, "priority")) {
        let _ = write!(out, "P{p} ");
    }
    out.push_str(&t.title);
    if shown(hidden, "tags") {
        write_tags(out, t);
    }
    if shown(hidden, "waiting") {
        write_waits(out, t);
    }
    match if shown(hidden, "comments") { t.comments } else { 0 } {
        0 => {}
        1 => out.push_str(" (1 comment)"),
        n => {
            let _ = write!(out, " ({n} comments)");
        }
    }
}

fn write_tags(out: &mut String, t: &Task) {
    if !t.tags.is_empty() {
        let _ = write!(out, " {{{}}}", t.tags.join(", "));
    }
}

fn write_waits(out: &mut String, t: &Task) {
    if !t.waiting_on.is_empty() {
        let ids: Vec<String> = t.waiting_on.iter().map(|id| format!("#{id}")).collect();
        let _ = write!(out, " (waits on {})", ids.join(", "));
    }
}

/// Tells an agent that moved or changed a task that it's still waiting; moving one anyway is allowed.
fn waits_note(store: &Store, t: &Task) -> store::Result<String> {
    let mut note = String::new();
    if !t.waiting_on.is_empty() && shown(&store.hidden_properties()?, "waiting") {
        write_waits(&mut note, t);
    }
    Ok(note)
}

fn task_detail(ctx: &Ctx, store: &Store, t: &Task) -> store::Result<String> {
    let hidden = store.hidden_properties()?;
    let comments = if shown(&hidden, "comments") { store.list_comments(t.id)? } else { Vec::new() };
    let images = if shown(&hidden, "images") { store.list_images(t.id)? } else { Vec::new() };
    let files = attachments::shown(&ctx.home, store.list_attachments(t.id)?);
    let files_of = |comment: Option<i64>| attachments::line(files.iter().filter(|f| f.comment_id == comment));
    let dir = &ctx.images;
    let paths = |comment: Option<i64>| -> Vec<String> {
        images.iter().filter(|i| i.comment_id == comment).map(|i| dir.join(&i.file).display().to_string()).collect()
    };
    let (created, updated) = (short_time(&t.created_at), short_time(&t.updated_at));
    let mut out = format!("{} {}", t.key(), t.title);
    if shown(&hidden, "tags") {
        write_tags(&mut out, t);
    }
    let _ = write!(out, "\nstatus: {}", t.status);
    // Right after the status, which it qualifies.
    if shown(&hidden, "waiting") {
        write_waits(&mut out, t);
    }
    if let Some(p) = t.priority.filter(|_| shown(&hidden, "priority")) {
        let _ = write!(out, ", priority: P{p}");
    }
    if t.human && shown(&hidden, "human") {
        out.push_str(", human: for the user, not for agents");
    }
    if t.escalated {
        out.push_str(", escalated to the user");
    }
    if shown(&hidden, "created") {
        let _ = write!(out, ", created {created}");
    }
    if updated != created && shown(&hidden, "updated") {
        let _ = write!(out, ", updated {updated}");
    }
    if !t.url.is_empty() && shown(&hidden, "url") {
        let _ = write!(out, "\nurl: {}", t.url);
    }
    out.push('\n');
    if !t.description.is_empty() && shown(&hidden, "description") {
        let _ = writeln!(out, "\n{}", t.description);
    }
    let own = paths(None);
    if !own.is_empty() {
        let _ = writeln!(out, "\nImages: {}", own.join(", "));
    }
    let own = files_of(None);
    if !own.is_empty() {
        let _ = writeln!(out, "\n{own}");
    }
    if !comments.is_empty() {
        let _ = writeln!(out, "\nComments ({}):", comments.len());
        for c in &comments {
            let _ = write!(out, "- {}, {}: {}", c.author, short_time(&c.created_at), c.body);
            let attached = paths(Some(c.id));
            if !attached.is_empty() {
                let sep = if c.body.is_empty() { "" } else { " " };
                let _ = write!(out, "{sep}[images: {}]", attached.join(", "));
            }
            let attached = files_of(Some(c.id));
            if !attached.is_empty() {
                // A comment may be its files alone.
                out.truncate(out.trim_end_matches(' ').len());
                let _ = write!(out, "\n  {attached}");
            }
            out.push('\n');
        }
    }
    out.truncate(out.trim_end().len());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tokio::io::{
        AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf,
    };

    use rmcp::ServiceExt;

    use super::*;

    const STATELESS: &str = "2026-07-28";

    /// The client side of a `kanzo mcp` on stdio.
    struct Agent {
        lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
        write: WriteHalf<DuplexStream>,
    }

    impl Agent {
        fn start(home: Home, folder: &std::path::Path) -> Self {
            let images = home.images();
            let ctx = Ctx {
                home,
                cwd: Some(folder.into()),
                repos: Vec::new(),
                remotes: Vec::new(),
                images,
                host: Default::default(),
            };
            let server = Kanzo { ctx: Arc::new(ctx), tool_router: Kanzo::tools() };
            let (ours, theirs) = tokio::io::duplex(1 << 16);
            tokio::spawn(async move { server.serve(tokio::io::split(theirs)).await.unwrap().waiting().await });
            let (read, write) = tokio::io::split(ours);
            Self { lines: BufReader::new(read).lines(), write }
        }

        /// The reply to `message`, or `None` for a notification.
        async fn send(&mut self, message: Value) -> Option<Value> {
            self.write.write_all(format!("{message}\n").as_bytes()).await.unwrap();
            let id = message.get("id")?;
            loop {
                let reply: Value = serde_json::from_str(&self.lines.next_line().await.unwrap().unwrap()).unwrap();
                if &reply["id"] == id {
                    return Some(reply);
                }
            }
        }
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    }

    fn board() -> (tempfile::TempDir, Home, Task) {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::open(dir.path().to_path_buf()).unwrap();
        let store = home.store().unwrap();
        let project = store.create_project("api", "", None).unwrap();
        let task = store.create_task(project.id, "Ship it", "").unwrap();
        (dir, home, task)
    }

    /// Serves `home`'s MCP over HTTP on a free port, as a shared board does.
    async fn shared(home: Home) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().nest_service("/mcp", http_service(home, CancellationToken::new()));
        tokio::spawn(async move { axum::serve(listener, app).await });
        port
    }

    fn authors(home: &Home, task: &Task) -> Vec<String> {
        home.store().unwrap().list_comments(task.id).unwrap().into_iter().map(|c| c.author).collect()
    }

    fn call_message(name: &str, args: Value, meta: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": name, "arguments": args, "_meta": meta } })
    }

    fn comment(task: &Task, meta: Value) -> Value {
        call_message("add_comment", json!({ "id": task.key(), "body": "done" }), meta)
    }

    fn text(reply: &Value) -> &str {
        reply["result"]["content"][0]["text"].as_str().unwrap()
    }

    const HANDOFF: &str = "Completed: the API\nRemaining: the tests\nVerified: cargo check\nNext step: run cargo test";

    /// A `tools/call` over HTTP as a client that never opened a session sends it; the raw reply.
    async fn post(port: u16, tool: &str, message: Value) -> String {
        let body = message.to_string();
        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let head = format!(
            "POST /mcp HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nMCP-Protocol-Version: {STATELESS}\r\n\
             Mcp-Method: tools/call\r\nMcp-Name: {tool}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        conn.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
        let mut reply = String::new();
        conn.read_to_string(&mut reply).await.unwrap();
        reply
    }

    fn stateless(client: Option<&str>) -> Value {
        let mut meta = json!({
            "io.modelcontextprotocol/protocolVersion": STATELESS,
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        if let Some(name) = client {
            meta["io.modelcontextprotocol/clientInfo"] = json!({ "name": name, "version": "1" });
        }
        meta
    }

    #[test]
    fn agents_see_what_a_task_waits_on_and_why_nothing_is_ready() {
        block_on(async {
            let (dir, home, blocker) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let mut call = async |name: &str, args: Value| -> String {
                let params = json!({ "name": name, "arguments": args, "_meta": stateless(None) });
                let message = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
                let reply = agent.send(message).await.unwrap();
                reply["result"]["content"][0]["text"].as_str().unwrap().to_string()
            };
            let waiting =
                call("create_task", json!({ "title": "Then this", "project": "api", "waits_on": blocker.key() })).await;
            assert_eq!(waiting, "Created api#2 in todo: Then this (waits on #1)");
            assert!(call("list_tasks", json!({ "project": "api" })).await.contains("Then this (waits on #1)"));
            assert!(call("get_task", json!({ "id": "api#2" })).await.contains("status: todo (waits on #1)"));

            call("update_task", json!({ "id": "api#1", "status": "doing" })).await;
            let next = call("next_task", json!({ "project": "api" })).await;
            assert_eq!(next, "Nothing ready in todo for api: 1 task waits on others.");
            let moved = call("update_task", json!({ "id": "api#2", "status": "doing" })).await;
            assert_eq!(moved, "Updated api#2, todo -> doing: Then this (waits on #1)");
            let next = call("next_task", json!({ "project": "api" })).await;
            assert_eq!(next, "Nothing in todo for api.");

            home.store().unwrap().set_property("waiting", false).unwrap();
            assert!(!call("get_task", json!({ "id": "api#2" })).await.contains("waits on"));
        });
    }

    #[test]
    fn agents_move_a_task_to_another_project() {
        block_on(async {
            let (dir, home, task) = board();
            home.store().unwrap().create_project("web", "", None).unwrap();
            let mut agent = Agent::start(home.clone(), dir.path());
            let mut call = async |name: &str, args: Value| -> String {
                let params = json!({ "name": name, "arguments": args, "_meta": stateless(None) });
                let message = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
                let result = &agent.send(message).await.unwrap()["result"];
                let text = result["content"][0]["text"].as_str().unwrap();
                if result["isError"] == true { format!("Error: {text}") } else { text.to_string() }
            };

            let moved = call("update_task", json!({ "id": task.key(), "project": "web", "status": "doing" })).await;
            assert_eq!(moved, "Updated api#1 -> web#1, todo -> doing: Ship it");
            let saved = home.store().unwrap().get_task(task.id).unwrap();
            assert_eq!((saved.key(), saved.status.as_str()), ("web#1".into(), "doing"));
            assert_eq!(call("get_task", json!({ "id": "api#1" })).await, "Error: no task api#1 (#1 is web#1)");

            // An unknown project refuses the whole update, and says which projects there are.
            let args = json!({ "id": "web#1", "project": "nope", "status": "review", "title": "Renamed" });
            assert_eq!(call("update_task", args).await, r#"Error: no project "nope" (projects: api, web)"#);
            let kept = home.store().unwrap().get_task(task.id).unwrap();
            assert_eq!((kept.key(), kept.status.as_str(), kept.title.as_str()), ("web#1".into(), "doing", "Ship it"));

            // Blank, or the project it's already in, changes nothing and says nothing extra.
            assert_eq!(call("update_task", json!({ "id": "web#1", "project": " " })).await, "Updated web#1: Ship it");
            assert_eq!(call("update_task", json!({ "id": "web#1", "project": "WEB" })).await, "Updated web#1: Ship it");
        });
    }

    #[test]
    fn a_joined_board_takes_calls_from_a_client_that_never_initialized() {
        block_on(async {
            let (_host_dir, host, task) = board();
            let port = shared(host.clone()).await;
            let guest_dir = tempfile::tempdir().unwrap();
            std::fs::write(guest_dir.path().join(share::FILE), format!("join 127.0.0.1:{port}\n")).unwrap();
            let mut agent = Agent::start(Home::open(guest_dir.path().to_path_buf()).unwrap(), guest_dir.path());

            let reply = agent.send(comment(&task, stateless(Some("claude-code")))).await.unwrap();
            assert_eq!(reply["result"]["isError"], false, "{reply}");
            assert_eq!(authors(&host, &task), ["claude-code"]);
        });
    }

    #[test]
    fn comments_are_signed_with_the_name_a_client_initialized_with() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let client = json!({ "name": "codex-mcp-client", "version": "1" });
            let params = json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client });
            agent.send(json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params })).await;
            agent.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;

            let meta = json!({ "io.modelcontextprotocol/clientInfo": { "name": "from-meta", "version": "1" } });
            agent.send(comment(&task, meta)).await;
            assert_eq!(authors(&home, &task), ["codex-mcp-client"]);
        });
    }

    #[test]
    fn a_comment_over_http_from_a_client_that_gives_no_name_is_signed_agent() {
        block_on(async {
            let (_dir, home, task) = board();
            let port = shared(home.clone()).await;
            let reply = post(port, "add_comment", comment(&task, stateless(None))).await;

            assert!(reply.contains("Comment added"), "{reply}");
            assert_eq!(authors(&home, &task), ["agent"]);
        });
    }

    #[test]
    fn a_handoff_saves_status_escalation_and_comment_in_one_call() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let args = json!({ "id": task.key(), "status": "review", "escalated": true, "comment": HANDOFF });
            let reply = agent.send(call_message("update_task", args, stateless(Some("claude-code")))).await.unwrap();
            assert_eq!(reply["result"]["isError"], false, "{reply}");
            assert_eq!(text(&reply), "Updated api#1, todo -> review: Ship it\nComment added as claude-code.");

            // What a restarted board reads back, and an agent that asks.
            let store = home.store().unwrap();
            let saved = store.get_task(task.id).unwrap();
            assert_eq!(
                (saved.status.as_str(), saved.escalated, saved.human, saved.comments),
                ("review", true, false, 1)
            );
            let comments = store.list_comments(task.id).unwrap();
            assert_eq!((comments[0].author.as_str(), comments[0].body.as_str()), ("claude-code", HANDOFF));
            let get = call_message("get_task", json!({ "id": task.key() }), stateless(None));
            let shown = agent.send(get).await.unwrap();
            assert!(text(&shown).contains("status: review, escalated to the user"), "{shown}");
            assert!(text(&shown).contains("Next step: run cargo test"), "{shown}");

            // The user drags it back to todo for more work: the escalation ends, and an agent takes it.
            store.move_task(task.id, "todo", None).unwrap();
            let next = call_message("next_task", json!({ "project": "api" }), stateless(None));
            let taken = agent.send(next).await.unwrap();
            assert!(text(&taken).starts_with("Moved to doing:\napi#1 Ship it"), "{taken}");
            assert!(!text(&taken).contains("escalated"), "{taken}");
            assert_eq!(authors(&home, &task), ["claude-code"]);
        });
    }

    #[test]
    fn an_update_without_a_comment_replies_and_saves_as_before() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let args = json!({ "id": task.key(), "status": "doing" });
            let reply = agent.send(call_message("update_task", args, stateless(None))).await.unwrap();
            assert_eq!(text(&reply), "Updated api#1, todo -> doing: Ship it");

            // A null comment is no comment.
            let args = json!({ "id": task.key(), "status": "review", "comment": null });
            let reply = agent.send(call_message("update_task", args, stateless(None))).await.unwrap();
            assert_eq!(text(&reply), "Updated api#1, doing -> review: Ship it");
            assert!(authors(&home, &task).is_empty());
        });
    }

    #[test]
    fn a_comment_that_is_empty_or_too_long_refuses_the_whole_update() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let before = home.store().unwrap().changes().unwrap();
            // 8193 characters but 16386 bytes.
            let wide = "é".repeat(8193);
            for comment in ["", "  \n ", wide.as_str()] {
                let args = json!({ "id": task.key(), "status": "review", "escalated": true, "comment": comment });
                let reply = agent.send(call_message("update_task", args, stateless(None))).await.unwrap();
                assert_eq!(reply["result"]["isError"], true, "{reply}");
                assert!(text(&reply).starts_with("comment is "), "{reply}");

                let store = home.store().unwrap();
                let saved = store.get_task(task.id).unwrap();
                assert_eq!((saved.status.as_str(), saved.escalated), ("todo", false));
                assert!(store.list_comments(task.id).unwrap().is_empty());
                assert_eq!(store.changes().unwrap(), before, "not even the change counter moved");
            }
        });
    }

    #[test]
    fn a_handoff_is_signed_with_the_name_a_client_initialized_with() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let client = json!({ "name": "codex-mcp-client", "version": "1" });
            let params = json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client });
            agent.send(json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params })).await;
            agent.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;

            let meta = json!({ "io.modelcontextprotocol/clientInfo": { "name": "from-meta", "version": "1" } });
            let args = json!({ "id": task.key(), "comment": HANDOFF });
            agent.send(call_message("update_task", args, meta)).await;
            assert_eq!(authors(&home, &task), ["codex-mcp-client"]);
        });
    }

    #[test]
    fn a_handoff_over_http_from_a_client_that_gives_no_name_is_signed_agent() {
        block_on(async {
            let (_dir, home, task) = board();
            let port = shared(home.clone()).await;
            let args = json!({ "id": task.key(), "status": "review", "comment": HANDOFF });
            let reply = post(port, "update_task", call_message("update_task", args, stateless(None))).await;

            assert!(reply.contains("Comment added as agent."), "{reply}");
            assert_eq!(authors(&home, &task), ["agent"]);
            assert_eq!(home.store().unwrap().get_task(task.id).unwrap().status, "review");
        });
    }

    #[test]
    fn a_joined_board_signs_a_handoff_with_the_clients_name() {
        block_on(async {
            let (_host_dir, host, task) = board();
            let port = shared(host.clone()).await;
            let guest_dir = tempfile::tempdir().unwrap();
            std::fs::write(guest_dir.path().join(share::FILE), format!("join 127.0.0.1:{port}\n")).unwrap();
            let mut agent = Agent::start(Home::open(guest_dir.path().to_path_buf()).unwrap(), guest_dir.path());

            let args = json!({ "id": task.key(), "status": "review", "escalated": true, "comment": HANDOFF });
            let reply = agent.send(call_message("update_task", args, stateless(Some("claude-code")))).await.unwrap();
            assert_eq!(reply["result"]["isError"], false, "{reply}");
            assert_eq!(authors(&host, &task), ["claude-code"]);
            let saved = host.store().unwrap().get_task(task.id).unwrap();
            assert_eq!((saved.status.as_str(), saved.escalated), ("review", true));
        });
    }

    #[test]
    fn a_handoff_keeps_hidden_properties_hidden() {
        block_on(async {
            let (dir, home, blocker) = board();
            let store = home.store().unwrap();
            let project = store.find_project("api").unwrap();
            let waits = TaskPatch { waits_on: Some(blocker.key()), ..Default::default() };
            let task = store.create_task_in(project.id, "Then this", waits).unwrap();
            for property in ["waiting", "comments"] {
                store.set_property(property, false).unwrap();
            }
            let mut agent = Agent::start(home.clone(), dir.path());

            let args = json!({ "id": task.key(), "status": "review", "escalated": true, "comment": HANDOFF });
            let reply = agent.send(call_message("update_task", args, stateless(None))).await.unwrap();
            assert_eq!(text(&reply), "Updated api#2, todo -> review: Then this\nComment added as agent.");
            let get = call_message("get_task", json!({ "id": task.key() }), stateless(None));
            let shown = agent.send(get).await.unwrap();
            let shown = text(&shown);
            assert!(!shown.contains("Next step") && !shown.contains("Comments ("), "{shown}");
            assert!(!shown.contains("waits on") && shown.contains("escalated to the user"), "{shown}");
            assert_eq!(store.list_comments(task.id).unwrap().len(), 1, "hidden, not dropped");
        });
    }

    #[test]
    fn agents_set_see_and_take_a_tasks_priority() {
        block_on(async {
            let (dir, home, _) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let mut call = async |tool: &str, args: Value| {
                let reply = agent.send(call_message(tool, args, stateless(None))).await.unwrap();
                (reply["result"]["isError"] == true, text(&reply).to_string())
            };
            let (_, created) =
                call("create_task", json!({ "title": "Fix login", "project": "api", "priority": "P1" })).await;
            assert_eq!(created, "Created api#2 in todo: Fix login");
            let (_, list) = call("list_tasks", json!({ "project": "api" })).await;
            assert!(list.contains("api#1 [todo] Ship it\napi#2 [todo] P1 Fix login"), "{list}");
            let (_, found) = call("list_tasks", json!({ "project": "api", "filter": "priority:<=P1" })).await;
            assert!(found.contains("api#2") && !found.contains("api#1"), "{found}");
            let (_, shown) = call("get_task", json!({ "id": "api#2" })).await;
            assert!(shown.contains("\nstatus: todo, priority: P1, created "), "{shown}");
            let waits = json!({ "title": "Then this", "project": "api", "priority": "P0", "waits_on": "api#1" });
            call("create_task", waits).await;
            let (_, waiting) = call("get_task", json!({ "id": "api#3" })).await;
            assert!(waiting.contains("\nstatus: todo (waits on #1), priority: P0, created "), "{waiting}");

            let (error, wrong) = call("update_task", json!({ "id": "api#1", "priority": "high" })).await;
            assert!(error && wrong.contains("P0 (highest)"), "{wrong}");
            let (_, taken) = call("next_task", json!({ "project": "api" })).await;
            assert!(taken.starts_with("Moved to doing:\napi#2 Fix login"), "P1 before none: {taken}");

            home.store().unwrap().set_property("priority", false).unwrap();
            let (_, hidden) = call("get_task", json!({ "id": "api#2" })).await;
            assert!(!hidden.contains("P1"), "{hidden}");
            let (_, list) = call("list_tasks", json!({ "project": "api" })).await;
            assert!(list.contains("api#2 [doing] Fix login") && !list.contains(" P"), "{list}");
            let (_, cleared) = call("update_task", json!({ "id": "api#2", "priority": "" })).await;
            assert_eq!(cleared, "Updated api#2: Fix login");
            assert_eq!(home.store().unwrap().get_task(2).unwrap().priority, None);
        });
    }

    #[test]
    fn create_task_and_update_task_take_an_optional_priority() {
        let router = Kanzo::tools();
        for tool in ["create_task", "update_task"] {
            let route = router.map.values().find(|r| r.attr.name == tool).unwrap();
            let schema = &route.attr.input_schema;
            assert_eq!(schema["properties"]["priority"]["type"], "string", "{tool}");
            assert!(!schema["required"].as_array().unwrap().iter().any(|r| r == "priority"), "{tool}");
        }
    }

    #[test]
    fn update_task_takes_an_optional_comment_and_escalation_and_the_tool_list_keeps_twelve_tools() {
        let router = Kanzo::tools();
        assert_eq!(router.map.len(), 12);
        let route = router.map.values().find(|r| r.attr.name == "update_task").unwrap();
        let schema = &route.attr.input_schema;
        assert_eq!(schema["properties"]["comment"]["type"], "string");
        assert_eq!(schema["properties"]["escalated"]["type"], "boolean");
        let required = schema["required"].as_array().unwrap();
        assert!(!required.iter().any(|r| r == "comment" || r == "escalated"));
    }

    /// A PNG's signature, then `n`, so each is a different image.
    fn png(n: u8) -> Vec<u8> {
        [&b"\x89PNG\r\n\x1a\n"[..], &[n]].concat()
    }

    fn data(bytes: &[u8]) -> Value {
        use base64::Engine;
        json!({ "data": base64::engine::general_purpose::STANDARD.encode(bytes), "mime": "image/png" })
    }

    /// The whole `result` of a tool call on stdio.
    async fn result(agent: &mut Agent, name: &str, args: Value) -> Value {
        agent.send(call_message(name, args, stateless(None))).await.unwrap()["result"].clone()
    }

    #[test]
    fn agents_attach_images_and_get_them_back() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let shot = dir.path().join("shot.PNG");
            std::fs::write(&shot, png(9)).unwrap();
            let images = json!([data(&png(1)), { "path": shot }]);
            let added =
                result(&mut agent, "add_comment", json!({ "id": "api#1", "body": "see", "images": images })).await;
            assert_eq!(added["content"][0]["text"], "Comment added to api#1 as agent.\n2 images attached.");
            let store = home.store().unwrap();
            let files: Vec<String> = store.list_images(task.id).unwrap().into_iter().map(|i| i.file).collect();
            assert_eq!(files.len(), 2);
            assert_eq!(std::fs::read(home.images().join(&files[1])).unwrap(), png(9));

            // Images on the task itself, as when pasted into its description.
            let args = json!({ "title": "Look", "project": "api", "images": [data(&png(2))] });
            let created = result(&mut agent, "create_task", args).await;
            assert_eq!(created["content"][0]["text"], "Created api#2 in todo: Look\n1 image attached.");
            let args = json!({ "id": "api#1", "images": [data(&png(3)), data(&png(1))] });
            let updated = result(&mut agent, "update_task", args).await;
            assert_eq!(updated["content"][0]["text"], "Updated api#1: Ship it\n2 images attached.");

            // Without with_images, the text alone, as before.
            let path = |f: &str| home.images().join(f).display().to_string();
            let own: Vec<String> =
                store.list_images(task.id).unwrap().into_iter().skip(2).map(|i| path(&i.file)).collect();
            let c = &store.list_comments(task.id).unwrap()[0];
            let shown = format!(
                "api#1 Ship it\nstatus: todo, created {}\n\nImages: {}\n\nComments (1):\n- agent, {}: see [images: {}, {}]",
                short_time(&task.created_at),
                own.join(", "),
                short_time(&c.created_at),
                path(&files[0]),
                path(&files[1]),
            );
            let plain = result(&mut agent, "get_task", json!({ "id": "api#1" })).await;
            assert_eq!(plain["content"].as_array().unwrap().len(), 1);
            assert_eq!(plain["content"][0]["text"], shown);

            // With it, each image once, then the same text first.
            let full = result(&mut agent, "get_task", json!({ "id": "api#1", "with_images": true })).await;
            let content = full["content"].as_array().unwrap();
            assert_eq!(content[0]["text"], shown);
            assert_eq!(content.len(), 4, "{full}");
            assert!(content[1..].iter().all(|c| c["type"] == "image" && c["mimeType"] == "image/png"));
            assert_eq!(content[1], data_content(&png(1)));
        });
    }

    fn data_content(bytes: &[u8]) -> Value {
        json!({ "type": "image", "data": data(bytes)["data"], "mimeType": "image/png" })
    }

    #[test]
    fn get_task_sends_five_images_and_names_the_rest() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let images: Vec<Value> = (0..7).map(|n| data(&png(n))).collect();
            result(&mut agent, "add_comment", json!({ "id": "api#1", "body": "", "images": images })).await;
            let files: Vec<String> =
                home.store().unwrap().list_images(task.id).unwrap().into_iter().map(|i| i.file).collect();
            let full = result(&mut agent, "get_task", json!({ "id": "api#1", "with_images": true })).await;
            let content = full["content"].as_array().unwrap();
            assert_eq!(content.len(), 7);
            assert_eq!(content[5], data_content(&png(4)));
            assert_eq!(content[6]["text"], format!("2 more images: get_image {}, {}", files[5], files[6]));

            let one = result(&mut agent, "get_image", json!({ "file": files[6] })).await;
            assert_eq!(one["content"][0], data_content(&png(6)));
            let whole = home.images().join(&files[6]).display().to_string();
            assert_eq!(result(&mut agent, "get_image", json!({ "file": whole })).await["content"][0]["type"], "image");
            for (file, error) in [
                ("../kanzo.db", r#""kanzo.db" is not an image Fuda saved"#),
                ("0123456789abcdef.svg", r#""0123456789abcdef.svg" is not an image Fuda saved"#),
                ("0123456789abcdef.png", "No image 0123456789abcdef.png on this board."),
            ] {
                let refused = result(&mut agent, "get_image", json!({ "file": file })).await;
                assert_eq!(
                    (refused["isError"].clone(), refused["content"][0]["text"].clone()),
                    (json!(true), json!(error))
                );
            }
        });
    }

    #[test]
    fn a_bad_image_is_refused_with_the_rest_of_the_call() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let jpeg_named_png = json!({ "data": data(&[0xff, 0xd8, 0xff])["data"], "mime": "image/png" });
            for (image, error) in [
                (json!({ "data": "not base64!", "mime": "image/png" }), "image data is not base64"),
                (jpeg_named_png, "the data is not image/png"),
                (
                    json!({ "data": data(&png(1))["data"], "mime": "image/svg+xml" }),
                    "paste a PNG, JPEG, GIF or WebP image",
                ),
                (json!({ "data": data(&png(1))["data"] }), "paste a PNG, JPEG, GIF or WebP image"),
                (json!({ "mime": "image/png" }), "Each image needs data and mime, or path."),
                (json!({ "path": "/nowhere/x.txt" }), "/nowhere/x.txt is not a PNG, JPEG, GIF or WebP file"),
            ] {
                let args = json!({ "id": "api#1", "body": "see", "images": [data(&png(2)), image] });
                let refused = result(&mut agent, "add_comment", args).await;
                assert_eq!(
                    (refused["isError"].clone(), refused["content"][0]["text"].clone()),
                    (json!(true), json!(error))
                );
            }
            let args = json!({ "id": "api#1", "status": "doing", "images": [{ "data": "", "mime": "image/png" }] });
            assert_eq!(result(&mut agent, "update_task", args).await["content"][0]["text"], "the image is empty");
            let store = home.store().unwrap();
            assert!(store.list_comments(task.id).unwrap().is_empty() && store.list_images(task.id).unwrap().is_empty());
            assert_eq!(store.get_task(task.id).unwrap().status, "todo");
            assert!(!home.images().exists(), "nothing saved");
        });
    }

    #[test]
    fn over_http_images_come_as_data_not_paths() {
        block_on(async {
            let (dir, home, task) = board();
            let port = shared(home.clone()).await;
            let shot = dir.path().join("shot.png");
            std::fs::write(&shot, png(1)).unwrap();
            let args = json!({ "id": task.key(), "body": "see", "images": [{ "path": shot }] });
            let refused = post(port, "add_comment", call_message("add_comment", args, stateless(None))).await;
            assert!(refused.contains("Over HTTP, send images as data and mime, not path."), "{refused}");

            let args = json!({ "id": task.key(), "body": "see", "images": [data(&png(1))] });
            let added = post(port, "add_comment", call_message("add_comment", args, stateless(None))).await;
            assert!(added.contains("1 image attached."), "{added}");
            let args = json!({ "id": task.key(), "with_images": true });
            let got = post(port, "get_task", call_message("get_task", args, stateless(None))).await;
            assert!(got.contains(r#"{"type":"image","data":"iVBORw0KGgoB","mimeType":"image/png"}"#), "{got}");
        });
    }

    #[test]
    fn a_joined_board_sends_local_images_to_the_host_and_back() {
        block_on(async {
            let (_host_dir, host, task) = board();
            let port = shared(host.clone()).await;
            let guest_dir = tempfile::tempdir().unwrap();
            std::fs::write(guest_dir.path().join(share::FILE), format!("join 127.0.0.1:{port}\n")).unwrap();
            let guest = Home::open(guest_dir.path().to_path_buf()).unwrap();
            let mut agent = Agent::start(guest.clone(), guest_dir.path());
            let shot = guest_dir.path().join("shot.png");
            std::fs::write(&shot, png(1)).unwrap();

            let args = json!({ "id": task.key(), "body": "see", "images": [{ "path": shot }] });
            let added = result(&mut agent, "add_comment", args).await;
            assert_eq!(added["content"][0]["text"], "Comment added to api#1 as agent.\n1 image attached.", "{added}");
            let file = host.store().unwrap().list_images(task.id).unwrap().remove(0).file;
            assert_eq!(std::fs::read(host.images().join(&file)).unwrap(), png(1));

            let full = result(&mut agent, "get_task", json!({ "id": task.key(), "with_images": true })).await;
            assert_eq!(full["content"][1], data_content(&png(1)), "{full}");
        });
    }

    fn file(bytes: &[u8], name: &str) -> Value {
        use base64::Engine;
        json!({ "data": base64::engine::general_purpose::STANDARD.encode(bytes), "name": name })
    }

    #[test]
    fn agents_attach_files_to_comments_and_tasks() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let notes = dir.path().join("notes.md");
            std::fs::write(&notes, "# Notes\n").unwrap();
            let files = json!([file(b"%PDF-1.7", "rapport.pdf"), { "path": notes }]);
            let args = json!({ "id": "api#1", "body": "", "images": [data(&png(1))], "files": files });
            let added = result(&mut agent, "add_comment", args).await;
            assert_eq!(
                added["content"][0]["text"],
                "Comment added to api#1 as agent.\n1 image attached.\n2 files attached."
            );
            let store = home.store().unwrap();
            let c = &store.list_comments(task.id).unwrap()[0];
            let attached = store.list_attachments(task.id).unwrap();
            let names: Vec<(&str, i64, Option<i64>)> =
                attached.iter().map(|a| (a.name.as_str(), a.size, a.comment_id)).collect();
            assert_eq!(names, [("rapport.pdf", 8, Some(c.id)), ("notes.md", 8, Some(c.id))]);
            assert_eq!(std::fs::read(home.files().join(&attached[1].file)).unwrap(), b"# Notes\n");
            assert_eq!(attached[0].computer, attachments::computer());
            assert_eq!(store.list_images(task.id).unwrap()[0].comment_id, Some(c.id));

            let args = json!({ "title": "Read", "project": "api", "files": [file(b"a,b\n", "data.csv")] });
            let created = result(&mut agent, "create_task", args).await;
            assert_eq!(created["content"][0]["text"], "Created api#2 in todo: Read\n1 file attached.");
            let args = json!({ "id": "api#1", "images": [data(&png(2))], "files": [file(b"PK\x05\x06", "a.zip")] });
            let updated = result(&mut agent, "update_task", args).await;
            assert_eq!(updated["content"][0]["text"], "Updated api#1: Ship it\n1 image attached.\n1 file attached.");
            let own = store.list_attachments(task.id).unwrap().pop().unwrap();
            assert_eq!((own.name.as_str(), own.comment_id), ("a.zip", None));
            assert_eq!(store.list_attachments(2).unwrap()[0].name, "data.csv");
        });
    }

    #[test]
    fn get_task_lists_files_and_says_which_are_not_here() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let big = [&b"%PDF-"[..], &vec![b'x'; 240 * 1024 - 5]].concat();
            let args = json!({ "id": "api#1", "files": [file(&big, "rapport.pdf")] });
            result(&mut agent, "update_task", args).await;
            let args = json!({ "id": "api#1", "body": "", "files": [file(b"# Notes", "notes.md")] });
            result(&mut agent, "add_comment", args).await;
            let store = home.store().unwrap();
            let gone = store.list_attachments(task.id).unwrap().remove(1).file;
            std::fs::remove_file(home.files().join(gone)).unwrap();
            let c = &store.list_comments(task.id).unwrap()[0];
            let t = store.get_task(task.id).unwrap();
            let (created, updated) = (short_time(&t.created_at), short_time(&t.updated_at));
            let updated = if updated == created { String::new() } else { format!(", updated {updated}") };
            let shown = format!(
                "api#1 Ship it\nstatus: todo, created {created}{updated}\n\nFiles: #1 rapport.pdf (240 KB)\n\nComments (1):\n- agent, {}:\n  Files: #2 notes.md (1 KB) (not here)",
                short_time(&c.created_at),
            );
            let got = result(&mut agent, "get_task", json!({ "id": "api#1" })).await;
            assert_eq!(got["content"][0]["text"], shown);
        });
    }

    #[test]
    fn get_attachment_sends_text_as_text_and_the_rest_as_base64() {
        block_on(async {
            let (dir, home, _task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let files = json!([file("# Notes é".as_bytes(), "my notes.md"), file(b"%PDF-1", "rapport.pdf")]);
            result(&mut agent, "update_task", json!({ "id": "api#1", "files": files })).await;
            let notes = result(&mut agent, "get_attachment", json!({ "id": 1 })).await;
            let resource =
                json!({ "uri": "fuda://files/1/my%20notes.md", "mimeType": "text/markdown", "text": "# Notes é" });
            assert_eq!(notes["content"], json!([{ "type": "resource", "resource": resource }]));
            let pdf = result(&mut agent, "get_attachment", json!({ "id": "#2" })).await;
            let resource =
                json!({ "uri": "fuda://files/2/rapport.pdf", "mimeType": "application/pdf", "blob": "JVBERi0x" });
            assert_eq!(pdf["content"], json!([{ "type": "resource", "resource": resource }]));

            let saved = home.store().unwrap().attachment(2).unwrap();
            std::fs::remove_file(home.files().join(saved.file)).unwrap();
            let away =
                format!("File #2 rapport.pdf is not on this computer; it was saved on {}.", attachments::computer());
            for (id, error) in
                [(json!(2), away.as_str()), (json!(9), "no attachment 9"), (json!("x"), "Pass a file's id, like 12.")]
            {
                let refused = result(&mut agent, "get_attachment", json!({ "id": id })).await;
                assert_eq!(
                    (refused["isError"].clone(), refused["content"][0]["text"].clone()),
                    (json!(true), json!(error))
                );
            }
        });
    }

    #[test]
    fn a_bad_file_is_refused_with_the_rest_of_the_call() {
        block_on(async {
            let (dir, home, task) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let page = dir.path().join("page.html");
            std::fs::write(&page, "<html>").unwrap();
            let refused_type = "attach a PDF, TXT, Markdown, CSV, JSON, log, ZIP, Word (.docx) or Excel (.xlsx) file";
            for (bad, error) in [
                (json!({ "data": "not base64!", "name": "a.pdf" }), "file data is not base64".to_string()),
                (file(b"<html>", "a.pdf"), "the data is not a .pdf file".into()),
                (file(b"<html>", "a.html"), refused_type.into()),
                (json!({ "data": "JVBERi0=" }), "Each file needs data and name, or path.".into()),
                (json!({ "path": page }), format!("{}: {refused_type}", page.display())),
                (json!({ "path": dir.path().join("gone.txt") }), "cannot read ".into()),
            ] {
                let args = json!({ "id": "api#1", "body": "see", "images": [data(&png(1))], "files": [file(b"ok", "a.txt"), bad] });
                let refused = result(&mut agent, "add_comment", args).await;
                assert_eq!(refused["isError"], true);
                assert!(refused["content"][0]["text"].as_str().unwrap().starts_with(&error), "{refused}");
            }
            let args = json!({ "id": "api#1", "status": "doing", "files": [file(b"", "a.txt")] });
            assert_eq!(result(&mut agent, "update_task", args).await["content"][0]["text"], "the file is empty");
            let store = home.store().unwrap();
            assert!(
                store.list_comments(task.id).unwrap().is_empty() && store.list_attachments(task.id).unwrap().is_empty()
            );
            assert_eq!(store.get_task(task.id).unwrap().status, "todo");
            assert!(!home.files().exists() && !home.images().exists(), "nothing saved");
        });
    }

    #[test]
    fn over_http_files_come_as_data_not_paths() {
        block_on(async {
            let (dir, home, task) = board();
            let port = shared(home.clone()).await;
            let notes = dir.path().join("notes.txt");
            std::fs::write(&notes, "hi").unwrap();
            let args = json!({ "id": task.key(), "body": "see", "files": [{ "path": notes }] });
            let refused = post(port, "add_comment", call_message("add_comment", args, stateless(None))).await;
            assert!(refused.contains("Over HTTP, send files as data and name, not path."), "{refused}");
            let args = json!({ "id": task.key(), "body": "see", "files": [file(b"hi", "notes.txt")] });
            let added = post(port, "add_comment", call_message("add_comment", args, stateless(None))).await;
            assert!(added.contains("1 file attached."), "{added}");
        });
    }

    #[test]
    fn a_joined_board_sends_local_files_to_the_host_and_reads_them_back() {
        block_on(async {
            let (_host_dir, host, task) = board();
            let port = shared(host.clone()).await;
            let guest_dir = tempfile::tempdir().unwrap();
            std::fs::write(guest_dir.path().join(share::FILE), format!("join 127.0.0.1:{port}\n")).unwrap();
            let guest = Home::open(guest_dir.path().to_path_buf()).unwrap();
            let mut agent = Agent::start(guest.clone(), guest_dir.path());
            let report = guest_dir.path().join("report.pdf");
            std::fs::write(&report, b"%PDF-1").unwrap();

            let args = json!({ "id": task.key(), "body": "see", "files": [{ "path": report }] });
            let added = result(&mut agent, "add_comment", args).await;
            assert_eq!(added["content"][0]["text"], "Comment added to api#1 as agent.\n1 file attached.", "{added}");
            let saved = host.store().unwrap().list_attachments(task.id).unwrap().remove(0);
            assert_eq!(saved.name, "report.pdf");
            assert_eq!(std::fs::read(host.files().join(&saved.file)).unwrap(), b"%PDF-1");
            assert!(!guest.files().exists(), "saved on the host only");

            let got = result(&mut agent, "get_attachment", json!({ "id": saved.id })).await;
            let resource =
                json!({ "uri": "fuda://files/1/report.pdf", "mimeType": "application/pdf", "blob": "JVBERi0x" });
            assert_eq!(got["content"][1], json!({ "type": "resource", "resource": resource }), "{got}");

            // A path the guest can't send is refused there, before the host is asked.
            let page = guest_dir.path().join("page.html");
            std::fs::write(&page, "<html>").unwrap();
            let args = json!({ "id": task.key(), "body": "see", "files": [{ "path": page }] });
            let refused = result(&mut agent, "add_comment", args).await;
            assert_eq!(refused["isError"], true);
            assert_eq!(host.store().unwrap().list_comments(task.id).unwrap().len(), 1);
        });
    }

    #[test]
    fn a_repo_linked_by_name_keeps_the_host_of_the_folders_remote() {
        let (_dir, home, _) = board();
        let images = home.images();
        let ctx = Ctx {
            home,
            cwd: None,
            repos: vec!["acme/api".into()],
            remotes: vec!["git@gitlab.com:acme/api.git".into()],
            images,
            host: Default::default(),
        };
        assert_eq!(ctx.remote("Acme/API"), "git@gitlab.com:acme/api.git");
        assert_eq!(ctx.remote("https://git.example.com/acme/api"), "https://git.example.com/acme/api");
        assert_eq!(ctx.remote("me/web"), "me/web");
    }

    #[test]
    fn agents_move_tasks_into_an_added_column_and_list_projects_names_the_columns() {
        block_on(async {
            let (dir, home, _) = board();
            let mut agent = Agent::start(home.clone(), dir.path());
            let mut call = async |name: &str, args: Value| -> String {
                let params = json!({ "name": name, "arguments": args, "_meta": stateless(None) });
                let message = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
                let reply = agent.send(message).await.unwrap();
                reply["result"]["content"][0]["text"].as_str().unwrap().to_string()
            };
            assert_eq!(call("list_projects", json!({})).await, "api: 1 open of 1", "unchanged without added columns");

            let qa = crate::store::ColumnPatch { label: Some("QA".into()), ..Default::default() };
            home.store().unwrap().add_column(qa).unwrap();
            assert_eq!(
                call("list_projects", json!({})).await,
                "api: 1 open of 1\nColumns: todo, doing, review, qa, done."
            );
            let moved = call("update_task", json!({ "id": "api#1", "status": "qa" })).await;
            assert_eq!(moved, "Updated api#1, todo -> qa: Ship it");
            call("create_task", json!({ "title": "Next", "project": "api" })).await;
            let next = call("next_task", json!({ "project": "api" })).await;
            assert!(next.contains("api#2") && home.store().unwrap().get_task(2).unwrap().status == "doing", "{next}");
            let wrong = call("update_task", json!({ "id": "api#1", "status": "nope" })).await;
            assert!(wrong.contains("todo, doing, review, qa, done"), "{wrong}");
        });
    }

    #[test]
    fn when_every_project_is_archived_the_hint_still_names_this_repo() {
        let (_dir, home, task) = board();
        let store = home.store().unwrap();
        store.move_task(task.id, "done", None).unwrap();
        for p in store.list_projects().unwrap() {
            store.set_project_archived(&p.slug, true).unwrap();
        }
        let images = home.images();
        let ctx = Ctx {
            home,
            cwd: None,
            repos: vec!["me/new".into()],
            remotes: Vec::new(),
            images,
            host: Default::default(),
        };
        let hint = ctx.project(&store, None).unwrap_err().to_string();
        assert!(hint.contains(store::ALL_ARCHIVED), "{hint}");
        assert!(hint.contains("create_project and repo \"me/new\""), "{hint}");
    }
}
