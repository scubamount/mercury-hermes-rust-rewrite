use super::*;
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct View {
    connection: Option<Arc<remote::Connection>>,
    sid: Option<String>,
    pub detach: Option<CancellationToken>,
    pub ready: bool,
    draft_loaded: bool,
    pub remote_projects: Vec<(String, String)>,
    pub scope: Option<String>,
    pub scopes_available: bool,
    pub roster_audience: Option<hermes_library::RosterAudience>,
    audience_available: bool,
    generation: u64,
    pub pending_queue: Vec<Queued>,
    pending: Option<PendingSubmission>,
    pub submitting: bool,
    pub settings_explicit: bool,
    settings_revision: u64,
    creating: bool,
    create_params: Option<Value>,
    quick_prompt: Option<String>,
    terminal_status: Option<(u64, hermes_engine::Status)>,
    pub tasks: Vec<Task<Message>>,
    pending_plugin: Option<PendingPluginCommand>,
}
struct PendingPluginCommand { connection: Arc<remote::Connection>, name:String, args:String, epoch:u64, session_id:Option<String> }
pub(super) struct Queued {
    pub id: String,
    pub status: String,
    pub text: String,
    pub generation: u64,
}
#[derive(Clone, Copy)]
pub(super) enum QueueAction {
    Resume,
    Cancel,
    MarkInterrupted(u64),
}
impl Drop for View {
    fn drop(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach.cancel();
        }
    }
}
impl View {
    pub fn is_remote(&self) -> bool { matches!(self.connection.as_ref().map(|c| &c.route), Some(remote::Route::Remote { .. })) }
    pub fn route_key(&self) -> Option<String> { self.connection.as_ref()?.route.view_key() }
    pub(super) fn connection(&self) -> Option<Arc<remote::Connection>> { self.connection.clone() }
    pub(super) fn connected(&self) -> bool { self.connection.as_ref().is_some_and(|connection|connection.is_open()) }
    pub fn remote_not_ready(&self) -> bool {
        !self.ready && self.is_remote()
    }
}
impl View {
    pub fn backend_route(&self) -> Option<&remote::Route> {
        self.connection.as_ref().map(|conn| &conn.route)
    }
}
#[cfg(test)]
impl View {
    pub fn has_startup_provider(&self, provider: &Config) -> bool {
        self.connection.as_ref().is_some_and(|connection| connection.has_startup_provider(provider))
    }
}

struct PendingSubmission {
    id: String,
    params: Value,
    from_composer: bool,
}

impl Hermes {
    pub(super) fn disconnect_gateway(&mut self, route: &remote::Route) -> Result<(), String> {
        if self.chat.connection.as_ref().is_some_and(|connection| &connection.route == route) {
            self.save_draft()?;
            self.bots.clear_remote();
            self.chat = View::default(); self.run_id = self.run_id.wrapping_add(1);
            self.current = None; self.session = None; self.sessions.clear(); self.tabs = tabs::State::default();
            self.history = History::default(); self.composer = text_editor::Content::new();
            self.draft_files = attachments::DraftFiles::default(); self.approvals.clear(); self.subagents.clear();
            self.running = false; self.stopping = false; self.rebuild_markdown(); self.terminal.clear_context(); self.slash.invalidate();
        }
        if let Some(connection) = self.gateway_pool.remove(route) { connection.close(); }
        Ok(())
    }
    pub(super) fn discard_signed_out(&mut self, route: &remote::Route) {
        if self.chat.connection.as_ref().is_some_and(|connection| &connection.route == route) {
            let _ = self.gateway_update(remote::Update::SignedOut);
        }
    }
    pub(super) fn select_gateway_scope(&mut self, scope: Option<String>) -> Task<Message> {
        if (!self.chat.scopes_available && self.chat.roster_audience.is_none()) || (self.chat.scope == scope && self.chat.roster_audience.is_none()) { return Task::none(); }
        if scope.as_ref().is_some_and(|id| !self.chat.remote_projects.iter().any(|(known, _)| known == id)) { return Task::none(); }
        if self.running { self.note("Wait for the current turn before changing scope."); return Task::none(); }
        if let Err(error) = self.save_draft() { self.error(error); return Task::none(); }
        if let Some(detach) = self.chat.detach.take() { detach.cancel(); }
        self.run_id = self.run_id.wrapping_add(1);
        self.bots.roster = false;
        self.chat.scope = scope; self.chat.roster_audience = None; self.chat.sid = None; self.chat.ready = false; self.chat.draft_loaded = false;
        self.chat.creating = false; self.chat.create_params = None; self.chat.pending = None; self.chat.pending_plugin = None;
        self.chat.pending_queue.clear(); self.chat.submitting=false; self.chat.generation=0; self.chat.terminal_status=None; self.chat.quick_prompt=None;
        self.current = None; self.session = None; self.sessions.clear(); self.tabs = tabs::State::default(); self.fresh_draft = false;
        self.history = History::default(); self.composer = text_editor::Content::new();
        self.draft_files = attachments::DraftFiles::default(); self.approvals.clear(); self.rebuild_markdown(); self.terminal.clear_context();
        self.slash.invalidate();
        self.list_gateway_chats();
        self.screen = Screen::Chat;
        Task::none()
    }
    pub(super) fn gateway_policy(&mut self, route: remote::Route, withdrawn: bool) -> Task<Message> {
        if !self.gateway_pool.contains_key(&route) { return Task::none(); }
        let selected = self.chat.connection.as_ref().is_some_and(|connection| connection.route == route);
        if withdrawn {
            if let (Some(library), remote::Route::Remote { origin, binding, token, .. }) = (&self.library, &route) && token.is_empty() {
                if let Err(error) = gateway_oauth::forget_withdrawn(library.root(), origin, binding) { self.error(error); }
            }
            if let Some(connection) = self.gateway_pool.remove(&route) { connection.close(); }
        }
        if selected {
            return self.gateway_update(if withdrawn { remote::Update::AccessWithdrawn } else { remote::Update::PolicyChanged });
        }
        if withdrawn && let (Some(library), Some(key)) = (&self.library, route.view_key()) {
            let path = remote::cache(&library.root().join("gateway-views"), &key);
            if let Err(error) = std::fs::remove_dir_all(path) && error.kind() != std::io::ErrorKind::NotFound {
                self.error(format!("Could not remove the revoked gateway cache: {error}"));
            }
        }
        Task::none()
    }
    pub(super) fn sync_selected_settings(&mut self) -> Task<Message> {
        self.chat.settings_explicit = true;
        if self.connections.config.mode != connections::Mode::Local || self.chat.submitting {
            return Task::none();
        }
        let Some(sid) = self.chat.sid.clone() else { return Task::none(); };
        let conn = match self.chat_connection() {
            Ok(conn) => conn,
            Err(error) => { self.error(error); return Task::none(); }
        };
        self.chat.settings_revision = self.chat.settings_revision.wrapping_add(1);
        let revision = self.chat.settings_revision;
        let selection = conn.select_settings();
        let provider = self.config.clone();
        let options = self.models.options.clone();
        let epoch = self.run_id;
        self.note("Applying chat settings…");
        Task::perform(async move { conn.configure_session(&sid, &provider, &options, selection).await },
            move |result| Message::Gateway(epoch, remote::Update::Configured(revision, result)))
    }
    pub fn restore_gateway_chat(&mut self, existing: Option<SessionSummary>) {
        let conn = match self.chat_connection() {
            Ok(c) => c,
            Err(e) => {
                self.error(e);
                return;
            }
        };
        if let remote::Route::Remote { .. } = &conn.route {
            let view_key = conn.route.view_key().expect("remote view key");
            let Some(library) = &self.library else {
                return;
            };
            let root = library.root();
            let dir = remote::cache(&root.join("gateway-views"), &view_key);
            let selected = secondary_session().or_else(|| {
                self.appearance.preferences.reopen_last_chat
                    .then(|| std::fs::read_to_string(dir.join("last-general-session")).ok()).flatten()
            });
            self.tabs = tabs::State::default();
            self.sessions.clear();
            if let Some(summary) = selected
                .and_then(|id| remote::remote_summary(root, &view_key, &json!({"id":id})))
            {
                self.open_gateway_chat(summary);
            } else {
                self.list_gateway_chats();
            }
        } else if let Some(summary) = existing {
            self.open_gateway_chat(summary);
        } else {
            self.create_chat();
        }
    }
    /// Re-open the current remote session so its model label reflects a
    /// provider change saved from Settings. The route itself is unchanged.
    /// Drop the current remote connection so the selected route is rebuilt
    /// with the newly accepted certificate pin.
    pub fn reset_gateway_connection(&mut self) {
        if let Some(detach) = self.chat.detach.take() {
            detach.cancel();
        }
        self.chat.connection = None;
        self.chat.ready = false;
    }
    pub fn refresh_gateway_chat(&mut self) -> Task<Message> {
        let (Some(conn), Some(sid)) = (self.chat.connection.clone(), self.chat.sid.clone()) else {
            return Task::none();
        };
        if !matches!(conn.route, remote::Route::Remote { .. }) {
            return Task::none();
        }
        if let Some(detach) = self.chat.detach.take() {
            detach.cancel();
        }
        self.run_id = self.run_id.wrapping_add(1);
        self.chat.ready = false;
        let detach = CancellationToken::new();
        self.chat.detach = Some(detach.clone());
        self.chat.tasks.push(conn.watch(sid, self.run_id, detach));
        Task::none()
    }
    pub fn refresh_gateway_route(&mut self) {
        let Some(root) = self.library.as_ref().map(|l| l.root().to_owned()) else {
            return;
        };
        let route = remote::Route::selected(&root, &self.connections);
        if let Ok(route) = &route
            && self
                .chat
                .connection
                .as_ref()
                .is_some_and(|c| c.matches(&root, route))
        {
            return;
        }
        if let Err(e) = self.save_draft() {
            self.error(e);
            return;
        }
        self.bots.clear_remote();
        self.chat = View::default();
        self.slash.invalidate();
        self.run_id = self.run_id.wrapping_add(1);
        self.message_menu = None;
        self.composer_menu = false;
        self.current = None;
        self.session = None;
        self.sessions.clear(); self.tabs = tabs::State::default();
        self.composer = text_editor::Content::new(); self.draft_files = attachments::DraftFiles::default();
        self.approvals.clear();
        self.subagents.clear();
        self.running = false;
        self.history = History::default();
        self.rebuild_markdown();
        self.sync_terminal_context();
        if let Err(e) = route {
            self.error(e);
            return;
        }
        if self.connections.config.mode == connections::Mode::Local {
            if let Some(library) = &self.library { self.tabs = tabs::State::load(library); }
            self.refresh_sessions();
        }
        let prior = self
            .library
            .as_ref()
            .and_then(|l| l.active_session().ok())
            .flatten();
        self.restore_gateway_chat(prior);
        if self.bots.roster && self.chat.is_remote() {
            let task = super::bots::update_remote(self, super::bots::Action::RemoteRefresh);
            self.chat.tasks.push(task);
        }
    }
    pub fn quick_chat(&mut self, prompt: String, new: bool) -> Task<Message> {
        if new && self.chat.roster_audience.is_some() { self.note("Return to General or a project to create a new chat."); return Task::none(); }
        if new || self.current.is_none() {
            self.create_chat();
        }
        if self.chat.creating || !self.chat.ready {
            self.chat.quick_prompt = Some(prompt);
            return Task::none();
        }
        self.composer = text_editor::Content::with_text(&prompt);
        self.send()
    }
    pub(super) fn pooled_gateway(&mut self, root: PathBuf, route: remote::Route) -> Arc<remote::Connection> {
        if let remote::Route::Remote { origin, .. } = &route {
            let stale: Vec<_> = self.gateway_pool.keys().filter(|key| matches!(key, remote::Route::Remote { origin: other, .. } if other == origin) && **key != route).cloned().collect();
            for key in stale { if let Some(connection) = self.gateway_pool.remove(&key) { connection.close(); } }
        }
        if let Some(connection) = self.gateway_pool.get(&route) { return connection.clone(); }
        let connection = remote::Connection::new(root, route.clone(), self.config.clone());
        self.chat.tasks.push(connection.clone().watch_policy());
        self.gateway_pool.insert(route, connection.clone());
        connection
    }
    pub(super) fn chat_connection(&mut self) -> Result<Arc<remote::Connection>, String> {
        let root = self
            .library
            .as_ref()
            .ok_or("Open a profile first")?
            .root()
            .to_owned();
        let route = remote::Route::selected(&root, &self.connections)?;
        if let Some(conn) = &self.chat.connection
            && conn.matches(&root, &route)
        {
            return Ok(conn.clone());
        }
        if let Some(detach) = self.chat.detach.take() {
            detach.cancel();
        }
        let conn = self.pooled_gateway(root, route);
        if self.chat.pending_plugin.as_ref().is_some_and(|pending|!Arc::ptr_eq(&pending.connection,&conn)){self.chat.pending_plugin=None;}
        self.chat.connection = Some(conn.clone());
        self.chat.ready = false;
        self.chat.draft_loaded = false;
        Ok(conn)
    }

    pub(super) fn run_plugin_command(&mut self,name:String,args:String)->Task<Message>{
        let connection=match self.chat_connection(){Ok(conn)=>conn,Err(error)=>{self.error(error);return Task::none()}};
        let epoch=self.run_id;
        if let Some(session_id)=self.chat.sid.clone().filter(|_|self.chat.ready){
            return dispatch_plugin_command(connection,session_id,epoch,name,args);
        }
        let session_id=self.chat.sid.clone();
        self.chat.pending_plugin=Some(PendingPluginCommand{connection,name,args,epoch,session_id:session_id.clone()});
        if session_id.is_some(){Task::none()}else{self.update(Message::NewChat)}
    }

    pub(super) fn plugin_target_is_current(&self,connection:&Arc<remote::Connection>,session_id:&str,epoch:u64)->bool{
        epoch==self.run_id && self.chat.sid.as_deref()==Some(session_id) && self.chat.ready
            && self.chat.connection.as_ref().is_some_and(|current|Arc::ptr_eq(current,connection))
    }

    fn dispatch_pending_plugin(&mut self,session_id:&str)->Task<Message>{
        let Some(pending)=self.chat.pending_plugin.take() else{return Task::none()};
        if pending.epoch!=self.run_id || pending.session_id.as_deref()!=Some(session_id)
            || self.chat.connection.as_ref().is_none_or(|conn|!Arc::ptr_eq(conn,&pending.connection)) { return Task::none(); }
        dispatch_plugin_command(pending.connection,session_id.to_owned(),pending.epoch,pending.name,pending.args)
    }
    pub fn find_chat(&self, id: &str) -> Option<SessionSummary> {
        if let Some(remote::Route::Remote { .. }) = self.chat.connection.as_ref().map(|conn| &conn.route) {
            return self.sessions.iter().find(|summary| summary.id == id).cloned().or_else(|| {
                let library = self.library.as_ref()?;
                let title = self.tabs.entries.iter().find(|tab| tab.id == id).map(|tab| tab.title.as_str()).unwrap_or("New chat");
                remote::remote_summary(library.root(), &self.chat.connection.as_ref()?.route.view_key()?, &json!({"id":id,"title":title,"project_id":self.chat.scope,"roster_audience":self.chat.roster_audience}))
            });
        }
        self.sessions
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .or_else(|| self.library.as_ref()?.session(id).ok())
    }
    pub fn open_gateway_chat(&mut self, summary: SessionSummary) {
        if self.draft_files.pending > 0 && self.current.as_ref().is_some_and(|current| current.id != summary.id) {
            self.note("Wait for the attachment to finish before opening another chat.");
            return;
        }
        let conn = match self.chat_connection() {
            Ok(c) => c,
            Err(e) => {
                self.error(e);
                return;
            }
        };
        if let Some(view_key) = conn.route.view_key() {
            let Some(library) = &self.library else { return };
            let expected = remote::remote_summary(library.root(), &view_key, &json!({"id":summary.id}));
            if expected.as_ref().is_none_or(|item| item.directory != summary.directory) {
                self.error("That chat belongs to another gateway or sign-in.");
                return;
            }
            if summary.roster_audience != self.chat.roster_audience || (self.chat.scopes_available && summary.project_id != self.chat.scope) {
                self.error("That chat belongs to another gateway scope.");
                return;
            }
        }
        if self.chat.pending_plugin.as_ref().is_some_and(|pending|pending.session_id.as_deref()!=Some(summary.id.as_str()) || !Arc::ptr_eq(&pending.connection,&conn)) {self.chat.pending_plugin=None;}
        if self.current.as_ref().is_some_and(|s| s.id == summary.id) && self.chat.ready {
            self.screen = Screen::Chat;
            return;
        }
        if let Err(e) = self.save_draft() {
            self.error(e);
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&summary.directory) {
            self.error(format!("Could not open the draft folder: {e}"));
            return;
        }
        let sid = match &conn.route {
            remote::Route::Local => summary.id.clone(),
            remote::Route::Remote { origin, .. } => {
                // Existing releases recorded their remote binding alongside a local transcript.
                let binding = std::fs::read(summary.directory.join("remote-session.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                binding
                    .as_ref()
                    .filter(|v| v["url"].as_str() == Some(origin))
                    .and_then(|v| v["session_id"].as_str())
                    .unwrap_or(&summary.id)
                    .to_owned()
            }
        };
        self.voice.stop_all();
        if let Some(detach) = self.chat.detach.take() {
            detach.cancel();
        }
        self.run_id = self.run_id.wrapping_add(1);
        self.chat.ready = false;
        self.chat.draft_loaded = false;
        self.chat.generation = 0;
        self.chat.terminal_status = None;
        self.chat.submitting = false;
        self.chat.pending = None;
        self.chat.creating = false;
        self.chat.create_params = None;
        self.running = false;
        self.stopping = false;
        self.approvals.clear();
        self.subagents.clear();
        self.session = None;
        self.history = History::default();
        self.rebuild_markdown();
        self.session_menu = None;
        self.message_menu = None;
        self.composer_menu = false;
        self.rename = None;
        self.follow_stream = true;
        self.chat_scroll = None;
        self.chat_anchor = None;
        self.pending_scroll_restore = false;
        let remote = matches!(&conn.route, remote::Route::Remote { .. });
        let draft = if remote { String::new() } else { std::fs::read_to_string(summary.directory.join("draft.txt")).unwrap_or_default() };
        self.composer = text_editor::Content::with_text(&draft);
        self.draft_files = match if remote { Ok(attachments::DraftFiles::default()) } else { attachments::DraftFiles::load(&summary.directory) } {
            Ok(files) => files,
            Err(e) => {
                self.error(e);
                attachments::DraftFiles::default()
            }
        };
        if let Some(library) = &self.library {
            match &conn.route {
                remote::Route::Local => {
                    if let Err(e) = library.select_session(&summary.id) {
                        self.error(e.to_string());
                    }
                }
                remote::Route::Remote { .. } => {
                    let dir = remote::cache(&library.root().join("gateway-views"), &conn.route.view_key().expect("remote view key"));
                    if self.chat.scope.is_none() && self.chat.roster_audience.is_none() && let Err(e) = std::fs::write(dir.join("last-general-session"), &sid) {
                        self.error(e.to_string());
                    }
                }
            }
        }
        self.fresh_draft = summary.is_empty_draft();
        self.refresh_archived_availability();
        self.tabs.activate(&summary, self.fresh_draft);
        self.current = Some(summary);
        self.save_tabs();
        let _ = self.files.reset(None);
        let _ = self.git.reset(None);
        self.sync_terminal_context();
        self.screen = Screen::Chat;
        let detach = CancellationToken::new();
        self.chat.detach = Some(detach.clone());
        self.chat.sid = Some(sid.clone());
        self.chat.tasks.push(conn.watch(sid, self.run_id, detach));
        self.list_gateway_chats();
    }
    pub(super) fn open_remote_roster(&mut self, summary: SessionSummary) {
        if !self.chat.is_remote() || summary.roster_audience.is_none() { return; }
        if self.running || self.draft_files.pending > 0 { self.note("Wait for the current work before switching chats."); return; }
        if let Err(error) = self.save_draft() { self.error(error); return; }
        if let Some(detach) = self.chat.detach.take() { detach.cancel(); }
        self.run_id = self.run_id.wrapping_add(1);
        self.chat.scope = None; self.chat.roster_audience = summary.roster_audience.clone();
        self.chat.sid = None; self.chat.ready = false; self.chat.draft_loaded = false;
        self.chat.creating = false; self.chat.create_params = None; self.chat.pending = None; self.chat.pending_plugin = None;
        self.chat.pending_queue.clear(); self.chat.submitting=false; self.chat.generation=0; self.chat.terminal_status=None; self.chat.quick_prompt=None;
        self.current = None; self.session = None; self.tabs = tabs::State::default(); self.history = History::default();
        self.composer = text_editor::Content::new(); self.draft_files = attachments::DraftFiles::default();
        self.approvals.clear(); self.subagents.clear(); self.rebuild_markdown(); self.terminal.clear_context(); self.slash.invalidate();
        self.open_gateway_chat(summary);
    }
    pub(super) fn close_deleted_roster(&mut self) {
        let directory=self.current.as_ref().map(|current|current.directory.clone());
        if let Some(detach)=self.chat.detach.take(){detach.cancel();}
        self.run_id=self.run_id.wrapping_add(1); self.bots.roster=false;
        self.chat.roster_audience=None; self.chat.scope=None; self.chat.sid=None; self.chat.ready=false; self.chat.draft_loaded=false;
        self.chat.pending=None; self.chat.pending_plugin=None; self.chat.creating=false; self.chat.create_params=None;
        self.chat.pending_queue.clear();self.chat.submitting=false;self.chat.generation=0;self.chat.terminal_status=None;self.chat.quick_prompt=None;self.fresh_draft=false;
        self.current=None;self.session=None;self.sessions.clear();self.tabs=tabs::State::default();self.history=History::default();
        self.composer=text_editor::Content::new();self.draft_files=attachments::DraftFiles::default();self.approvals.clear();self.subagents.clear();
        self.running=false;self.stopping=false;self.rebuild_markdown();self.terminal.clear_context();self.slash.invalidate();
        if let Some(directory)=directory && let Err(error)=std::fs::remove_dir_all(directory) && error.kind()!=std::io::ErrorKind::NotFound {self.error(format!("Could not remove the deleted chat cache: {error}"));}
        self.list_gateway_chats();
    }
    pub fn create_gateway_chat(&mut self) {
        if self.chat.roster_audience.is_some() { self.note("Return to General or a project to create a new chat."); return; }
        if self.chat.creating {
            return;
        }
        let conn = match self.chat_connection() {
            Ok(c) => c,
            Err(e) => {
                self.error(e);
                return;
            }
        };
        let mut params = json!({"source":"gui","title":"New chat"});
        if conn.route != remote::Route::Local && self.chat.scopes_available {
            if let Some(project_id) = &self.chat.scope { params["project_id"] = json!(project_id); }
        }
        if conn.route == remote::Route::Local {
            if let Some(project) = &self.project {
                params["project_id"] = json!(project.id);
                params["cwd"] = json!(project.path);
            }
            if !self.config.model.trim().is_empty() {
                params["model"] = json!(self.config.model);
            }
            params["generation_options"] = json!(self.models.options);
        }
        let retry = self.chat.create_params.as_ref().filter(|old| {
            let mut old = (*old).clone();
            old.as_object_mut().unwrap().remove("request_id");
            old == params
        });
        if let Some(old) = retry {
            params = old.clone();
        } else {
            params["request_id"] = json!(uuid::Uuid::new_v4().to_string());
        }
        self.chat.create_params = Some(params.clone());
        self.chat.creating = true;
        let epoch = self.run_id;
        self.chat.tasks.push(Task::perform(
            async move {
                let created = conn.request("session.create", params).await?;
                created["session_id"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "The gateway returned no session ID".into())
            },
            move |result| Message::Gateway(epoch, remote::Update::Created(result)),
        ));
    }
    pub fn list_gateway_chats(&mut self) {
        let Some(conn) = self.chat.connection.clone() else {
            return;
        };
        let archive = match self.archive_filter {
            ArchiveFilter::Active => "active",
            ArchiveFilter::Archived => "archived",
            ArchiveFilter::All => "all",
        };
        let query = json!({"scope":"stored","query":self.search,"archive":archive,"limit":1000});
        let epoch = self.run_id;
        if matches!(&conn.route, remote::Route::Remote { .. }) {
            let projects = conn.clone();
            self.chat.tasks.push(Task::perform(async move { projects.request("projects.list", json!({})).await }, move |result| Message::Gateway(epoch, remote::Update::Projects(result))));
        }
        self.chat.tasks.push(Task::perform(
            async move { conn.request("session.list", query).await },
            move |result| Message::Gateway(epoch, remote::Update::Listed(result)),
        ));
    }
    fn gateway_control(&self, method: &'static str, mut params: Value) -> Task<Message> {
        let (Some(conn), Some(sid)) = (self.chat.connection.clone(), self.chat.sid.as_ref()) else {
            return Task::none();
        };
        params["session_id"] = json!(sid);
        let epoch = self.run_id;
        Task::perform(
            async move { conn.request(method, params).await },
            move |result| Message::Gateway(epoch, remote::Update::Controlled(result)),
        )
    }
    pub fn rename_gateway(&self, title: String, epoch: u64) -> Result<Task<Message>, String> {
        let (Some(conn), Some(sid)) = (self.chat.connection.clone(), self.chat.sid.clone()) else {
            return Err("The chat is not connected to its profile gateway.".into());
        };
        let params = json!({"session_id":sid,"title":title.clone()});
        Ok(Task::perform(
            async move { conn.request("session.title", params).await.map(|_| title) },
            move |result| Message::Gateway(epoch, remote::Update::Renamed(result)),
        ))
    }
    pub fn set_gateway_pin(&mut self, id: String, pinned: bool) -> Result<Task<Message>, String> {
        let conn = self.chat_connection()?;
        let message_id = id.clone();
        let epoch = self.run_id;
        Ok(Task::perform(
            async move {
                conn.request("catalog.session.set", json!({"session_id":id,"pinned":pinned})).await
            },
            move |result| Message::CatalogPinned(epoch, message_id, pinned, result),
        ))
    }
    pub fn set_gateway_archive(&mut self, id: String, archived: bool) -> Result<Task<Message>, String> {
        let conn = self.chat_connection()?;
        let message_id = id.clone();
        let epoch = self.run_id;
        Ok(Task::perform(
            async move {
                conn.request("catalog.session.set", json!({"session_id":id,"archived":archived})).await
            },
            move |result| Message::CatalogSessionChanged(epoch, message_id, archived, result),
        ))
    }
    pub fn interrupt_gateway(&mut self) -> Task<Message> {
        if !self.running || !self.chat.ready {
            return Task::none();
        }
        self.stopping = true;
        self.gateway_control(
            "session.interrupt",
            json!({"execution_generation":self.chat.generation}),
        )
    }
    pub fn change_pending(&self, sid: String, id: String, action: QueueAction) -> Task<Message> {
        if self.current.as_ref().is_none_or(|c| c.id != sid) || !self.chat.ready {
            return Task::none();
        }
        let Some(entry) = self.chat.pending_queue.iter().find(|entry| entry.id == id) else {
            return Task::none();
        };
        match action {
            QueueAction::Resume if entry.status == "parked" => {
                self.gateway_control("prompt.resume_parked", json!({"admission_id":id}))
            }
            QueueAction::Cancel if matches!(entry.status.as_str(), "queued" | "parked") => {
                self.gateway_control("prompt.cancel", json!({"admission_id":id}))
            }
            QueueAction::MarkInterrupted(generation)
                if entry.status == "unknown" && entry.generation == generation =>
            {
                self.gateway_control(
                    "prompt.resolve_unknown",
                    json!({"admission_id":id,"execution_generation":generation}),
                )
            }
            _ => Task::none(),
        }
    }
    /// Claim one decision for this prompt. The first call marks it in flight and returns true; a
    /// second call before the settled snapshot arrives changes nothing and returns false.
    pub fn claim_approval(&mut self, prompt: &str, generation: u64) -> bool {
        self.approvals
            .iter()
            .any(|a| a.call.id == prompt && a.generation == generation)
            && self.approvals_in_flight.insert((prompt.to_owned(), generation))
    }
    pub fn answer_gateway(&mut self, prompt: String, generation: u64, yes: bool) -> Task<Message> {
        // One decision per prompt: a second click before the settled snapshot arrives is ignored,
        // and both buttons stay disabled until that snapshot clears the prompt.
        if !self.claim_approval(&prompt, generation) {
            return Task::none();
        }
        self.gateway_control(
            "approval.respond",
            json!({"prompt_id":prompt, "request_id":prompt,
            "execution_generation":generation, "choice":if yes { "once" } else { "deny" }}),
        )
    }
    pub fn submit_gateway(&mut self, prompt: String) -> Task<Message> {
        self.submit_gateway_prompt(prompt, true)
    }

    pub(super) fn submit_gateway_prompt(&mut self, prompt: String, from_composer: bool) -> Task<Message> {
        if self.chat.submitting {
            return Task::none();
        }
        if !self.chat.ready {
            self.error("Wait for the chat to connect before sending.");
            return Task::none();
        }
        let (Some(conn), Some(sid), Some(current)) =
            (self.chat.connection.clone(), self.chat.sid.as_ref(), self.current.as_ref())
        else {
            return Task::none();
        };
        let files = if from_composer { self.draft_files.files.clone() } else { Vec::new() };
        let mut params = json!({"session_id":sid,"text":prompt});
        if !files.is_empty() {
            params["attachments"] = json!(files);
        }
        let local = conn.route == remote::Route::Local;
        let provider = self.config.clone();
        let options = self.models.options.clone();
        let explicit = self.chat.settings_explicit;
        // Retrying text after changing settings is a new intentional submission.
        // These client fields never enter the gateway wire payload.
        if local {
            params["client_model"] = json!(provider.model);
            params["client_options"] = json!(options);
            params["client_provider"] = json!(provider.base_url);
        }
        let id = self
            .chat
            .pending
            .as_ref()
            .filter(|pending| pending.params == params && pending.from_composer == from_composer)
            .map(|pending| pending.id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        self.chat.pending = Some(PendingSubmission { id: id.clone(), params: params.clone(), from_composer });
        self.chat.submitting = true;
        let selection = conn.select_settings();
        let sid = sid.clone();
        if local {
            params.as_object_mut().unwrap().remove("client_model");
            params.as_object_mut().unwrap().remove("client_options");
            params.as_object_mut().unwrap().remove("client_provider");
        }
        params["submission_id"] = json!(id);
        if self.running {
            params["queued"] = json!(true);
        }
        let directory = current.directory.clone();
        let epoch = self.run_id;
        Task::perform(
            async move {
                let result = async {
                if matches!(&conn.route, remote::Route::Remote { .. }) && !files.is_empty() {
                    use base64::{Engine, engine::general_purpose::STANDARD};
                    let mut refs = Vec::with_capacity(files.len());
                    for file in files {
                        let bytes = file.data(&directory).map_err(|e| format!("Could not stage {}: {e}", file.name))?;
                        let upload = conn.request("file.attach", json!({"session_id":params["session_id"],
                            "name":file.name, "data_url":format!("data:{};base64,{}", file.media_type, STANDARD.encode(bytes))})).await?;
                        refs.push(upload.get("attachment").cloned().ok_or("Gateway returned no staged attachment reference")?);
                    }
                    params["attachments"] = Value::Array(refs);
                }
                if local { conn.submit_selected(&sid, params, &provider, &options, selection, explicit).await }
                else { conn.request("prompt.submit", params).await }
            }.await;
                (id, result)
            },
            move |(id, result)| Message::Gateway(epoch, remote::Update::Submitted(id, result)),
        )
    }
    pub fn gateway_update(&mut self, update: remote::Update) -> Task<Message> {
        use remote::Update;
        let mut followup = Task::none();
        match update {
            Update::PolicyChanged | Update::AccessWithdrawn | Update::SignedOut => {
                let signed_out = matches!(update, Update::SignedOut);
                let withdrawn = matches!(update, Update::AccessWithdrawn | Update::SignedOut);
                let draft_error = if withdrawn { None } else { self.save_draft().err() };
                if withdrawn && let Some(route) = self.chat.connection.as_ref().map(|c| c.route.clone()) {
                    if let Some(connection) = self.gateway_pool.remove(&route) { connection.close(); }
                }
                if withdrawn && let (Some(library), Some(key)) = (&self.library, self.chat.connection.as_ref().and_then(|c| c.route.view_key())) {
                    let path = remote::cache(&library.root().join("gateway-views"), &key);
                    if let Err(error) = std::fs::remove_dir_all(path) && error.kind() != std::io::ErrorKind::NotFound {
                        self.error(format!("Could not remove the revoked gateway cache: {error}"));
                    }
                }
                if let Some(detach) = self.chat.detach.take() { detach.cancel(); }
                self.run_id = self.run_id.wrapping_add(1);
                self.chat.sid = None; self.chat.ready = false; self.chat.draft_loaded = false;
                self.chat.creating = false; self.chat.create_params = None; self.chat.pending = None; self.chat.pending_plugin = None;
                self.chat.pending_queue.clear(); self.chat.submitting=false; self.chat.generation=0; self.chat.terminal_status=None; self.chat.quick_prompt=None;
                self.chat.scope = None; self.chat.roster_audience = None; self.chat.scopes_available = false; self.chat.audience_available = false; self.chat.remote_projects.clear();
                self.current = None; self.session = None; self.sessions.clear(); self.tabs = tabs::State::default(); self.fresh_draft = false;
                self.history = History::default(); self.composer = text_editor::Content::new(); self.archive_results = None;
                self.draft_files = attachments::DraftFiles::default(); self.approvals.clear(); self.subagents.clear();
                self.terminal.clear_context();
                self.slash.invalidate();
                self.running = false; self.stopping = false; self.rebuild_markdown();
                if signed_out { self.note("Signed out of this gateway."); }
                else if withdrawn { self.error("Gateway membership was withdrawn."); }
                else {
                    if let Some(error) = draft_error {
                        self.error(format!("Gateway permissions changed. Could not save your draft: {error}"));
                    } else {
                        self.note("Gateway permissions changed. Select an available chat.");
                    }
                    self.list_gateway_chats();
                }
            }
            Update::Configured(revision, result) => {
                if revision != self.chat.settings_revision { return Task::none(); }
                match result {
                    Ok(_) => self.note("Chat settings applied"),
                    Err(error) => self.error(error),
                }
            }
            Update::Created(result) => {
                self.chat.creating = false;
                match result {
                    Err(e) => {if self.chat.pending_plugin.as_ref().is_some_and(|pending|pending.epoch==self.run_id){self.chat.pending_plugin=None;}self.error(e)},
                    Ok(id) => {
                        if let Some(pending)=self.chat.pending_plugin.as_mut(){
                            if pending.epoch==self.run_id && self.chat.connection.as_ref().is_some_and(|conn|Arc::ptr_eq(conn,&pending.connection)) {pending.session_id=Some(id.clone());}
                            else {self.chat.pending_plugin=None;}
                        }
                        let Some(library) = &self.library else {
                            return Task::none();
                        };
                        let summary = match self.chat.connection.as_ref().map(|c| &c.route) {
                            Some(remote::Route::Remote { .. }) => {
                                remote::remote_summary(library.root(), &self.chat.connection.as_ref().unwrap().route.view_key().unwrap(), &json!({"id":id, "project_id":self.chat.scope}))
                            }
                            _ => library.session(&id).ok(),
                        };
                        if let Some(summary) = summary {
                            self.open_gateway_chat(summary);
                        } else {
                            self.error("The new session is missing from the selected profile.");
                        }
                    }
                }
            }
            Update::Listed(result) => {
                if self.chat.is_remote() && !self.chat.connected() { return Task::none(); }
                let Ok(rows) = result else {
                    if let Err(e) = result {
                        self.error(e);
                    }
                    return Task::none();
                };
                let Some(library) = &self.library else {
                    return Task::none();
                };
                if let Some(remote::Route::Remote { .. }) =
                    self.chat.connection.as_ref().map(|c| &c.route)
                {
                    self.chat.audience_available = rows["audience_available"] == true;
                    self.chat.scopes_available = rows["project_scope_available"] == true && self.chat.audience_available;
                    let sessions: Vec<_> = rows["sessions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|row| !self.chat.audience_available || remote::in_project_scope(row,None)
                            || row["project_id"].as_str().is_some_and(|id| remote::in_project_scope(row,Some(id))))
                        .filter_map(|row| remote::remote_summary(library.root(), &self.chat.connection.as_ref().unwrap().route.view_key().unwrap(), row))
                        .collect();
                    if self.chat.scopes_available {
                        for id in sessions.iter().filter_map(|s| s.project_id.as_ref()) {
                            if !self.chat.remote_projects.iter().any(|(known, _)| known == id) { self.chat.remote_projects.push((id.clone(), format!("Project {}", id.chars().take(8).collect::<String>()))); }
                        }
                        self.sessions = remote::scoped_sessions(sessions, self.chat.scope.as_deref());
                    } else { self.chat.scope = None; self.sessions = sessions; }
                    // Launch lists before creating, so a window with no chat to reopen gets a new
                    // one in the scope the gateway reports. Without it the composer can never send.
                    if self.current.is_none() && self.chat.roster_audience.is_none() {
                        self.create_gateway_chat();
                    }
                    if self.chat.ready && let Some(current) = &self.current
                        && let Some(summary) = self.sessions.iter().find(|summary| summary.id == current.id).cloned() {
                        self.tabs.activate(&summary, self.fresh_draft); self.current = Some(summary);
                    }
                }
            }
            Update::Projects(result) => {
                if let Ok(rows) = result {
                    for row in rows["projects"].as_array().into_iter().flatten() {
                        if let (Some(id), Some(name)) = (row["id"].as_str(), row["name"].as_str()) {
                            if let Some(project) = self.chat.remote_projects.iter_mut().find(|(known, _)| known == id) { project.1 = name.into(); }
                            else { self.chat.remote_projects.push((id.into(), name.into())); }
                        }
                    }
                }
            }
            Update::Snapshot(snapshot) => {
                let was_running = self.running;
                let was_ready = self.chat.ready;
                if matches!(self.chat.connection.as_ref().map(|c| &c.route), Some(remote::Route::Remote { .. })) {
                    if !remote::snapshot_in_scope(&snapshot,self.chat.scope.as_deref(),self.chat.roster_audience.as_ref(),self.chat.audience_available) {
                        return self.gateway_update(Update::PolicyChanged);
                    }
                }
                if !self.chat.draft_loaded && matches!(self.chat.connection.as_ref().map(|c| &c.route), Some(remote::Route::Remote { .. })) {
                    if let Some(current) = &self.current {
                        let draft = std::fs::read_to_string(current.directory.join("draft.txt")).unwrap_or_default();
                        self.composer = text_editor::Content::with_text(&draft);
                        self.draft_files = attachments::DraftFiles::load(&current.directory).unwrap_or_default();
                    }
                    self.chat.draft_loaded = true;
                }
                let mut history = match remote::history(&snapshot) {
                    Ok(h) => h,
                    Err(e) => {
                        self.error(e);
                        return Task::none();
                    }
                };
                self.chat.ready = true;
                if !was_ready { self.list_gateway_chats(); }
                if !was_ready && self.bots.roster && self.chat.is_remote() {
                    let task=super::bots::update_remote(self,super::bots::Action::RemoteRefresh); self.chat.tasks.push(task);
                }
                if !was_running { self.sync_terminal_context(); }
                self.chat.generation = snapshot["execution_generation"]
                    .as_u64()
                    .or(snapshot["info"]["execution_generation"].as_u64())
                    .unwrap_or_default();
                self.running = snapshot["running"].as_bool().unwrap_or(false);
                let pending = snapshot["pending"].as_array().into_iter().flatten();
                self.chat.pending_queue = pending
                    .clone()
                    .filter_map(|p| {
                        let status = p["status"].as_str()?;
                        if status == "started" {
                            return None;
                        }
                        Some(Queued {
                            id: p["admission_id"].as_str()?.into(),
                            status: status.into(),
                            text: p["text"].as_str().unwrap_or_default().into(),
                            generation: p["execution_generation"].as_u64().unwrap_or(0),
                        })
                    })
                    .collect();
                if let Some(active) = pending.into_iter().find(|p| p["status"] == "started")
                    && active["turn_index"].as_u64() == Some(history.turns.len() as u64)
                    && let Some(prompt) = active["text"].as_str()
                {
                    history.turns.push(hermes_engine::Turn {
                        prompt: prompt.into(),
                        model: active["model"].as_str().unwrap_or_default().into(),
                        context: String::new(),
                        attachments: serde_json::from_value(active["attachments"].clone())
                            .unwrap_or_default(),
                        entries: vec![],
                        status: hermes_engine::Status::Running,
                    });
                }
                if snapshot.get("native_history").is_none()
                    && !self.running
                    && let Some((gen_id, status)) = &self.chat.terminal_status
                    && *gen_id == self.chat.generation
                    && let Some(last) = history.turns.last_mut()
                {
                    last.status = status.clone();
                }
                if self.running && !was_running {
                    self.statusbar.turn_started();
                }
                if !self.running {
                    self.stopping = false;
                    if was_running {
                        self.statusbar.turn_finished();
                        self.refresh_sessions();
                    }
                }
                self.accept_snapshot(history);
                let plugin= self.chat.sid.clone().map(|sid|self.dispatch_pending_plugin(&sid)).unwrap_or_else(Task::none);
                if was_running && !self.running && let Some(sid) = self.chat.sid.clone()
                    && self.history.turns.last().is_some_and(|turn| turn.status == hermes_engine::Status::Complete
                        && turn.entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if !text.trim().is_empty()))) {
                    super::starter::note_finished(self, &sid);
                }
                let reply = if was_running && !self.running { self.read_finished_reply() } else { Task::none() };
                let scroll = if self.follow_stream { self.schedule_chat_scroll_restore() } else { Task::none() };
                followup = Task::batch([plugin, super::slash::refresh(self), reply, scroll]);
                self.approvals = snapshot["prompts"]
                    .as_array()
                    .map(|v| v.iter().collect::<Vec<_>>())
                    .unwrap_or_else(|| snapshot.get("pending_approval").into_iter().collect())
                    .into_iter()
                    .filter_map(|p| {
                        let id = p["prompt_id"].as_str().or(p["request_id"].as_str())?;
                        Some(Approval {
                            generation: p["execution_generation"]
                                .as_u64()
                                .unwrap_or(self.chat.generation),
                            call: ToolCall {
                                id: id.into(),
                                name: p["tool_name"].as_str().unwrap_or("tool").into(),
                                arguments: p["command"]
                                    .as_str()
                                    .or(p["description"].as_str())
                                    .unwrap_or_default()
                                    .into(),
                            },
                        })
                    })
                    .collect();
                // A prompt the snapshot no longer lists has settled; keep only live in-flight ones.
                self.approvals_in_flight.retain(|(id, generation)| {
                    self.approvals.iter().any(|a| &a.call.id == id && a.generation == *generation)
                });
                self.fresh_draft = self.history.turns.is_empty() && !self.running;
                self.refresh_archived_availability();
                if let Some(prompt) = self.chat.quick_prompt.take() {
                    self.composer = text_editor::Content::with_text(&prompt);
                    return self.send();
                }
            }
            Update::Event(frame) => {
                let p = &frame["payload"];
                match frame["type"].as_str().unwrap_or_default() {
                    "message.complete" => {
                        if let Some(status) = remote::terminal_status(p) {
                            self.chat.terminal_status = Some((
                                frame["execution_generation"]
                                    .as_u64()
                                    .unwrap_or(self.chat.generation),
                                status.clone(),
                            ));
                            if let Some(turn) = self.history.turns.last_mut() {
                                turn.status = status.clone();
                            }
                            if let hermes_engine::Status::Failed(e) = status {
                                self.error(e);
                            }
                        }
                    }
                    "message.error" | "error" => {
                        self.error(p["message"].as_str().unwrap_or("Gateway request failed"))
                    }
                    "message.warning" => {
                        if let Some(message) = p["message"].as_str() {
                            self.note(message);
                        }
                    }
                    "message.delta" => {
                        let delta = p["text"].as_str().unwrap_or_default();
                        if let Some(turn) = self
                            .history
                            .turns
                            .last_mut()
                            .filter(|t| t.status == hermes_engine::Status::Running)
                        {
                            if !matches!(turn.entries.last(), Some(Entry::Assistant {calls,..}) if calls.is_empty())
                            {
                                turn.entries.push(Entry::Assistant {
                                    continuation: None,
                                    text: String::new(),
                                    calls: vec![],
                                });
                                if let Some(items) = self.rendered.last_mut() {
                                    items.push(Some(markdown::Content::parse("")));
                                }
                            }
                            if let Some(Entry::Assistant { text, .. }) = turn.entries.last_mut() {
                                if p["offset"]
                                    .as_u64()
                                    .is_none_or(|n| n == text.encode_utf16().count() as u64)
                                {
                                    text.push_str(delta);
                                    if let Some(Some(content)) =
                                        self.rendered.last_mut().and_then(|items| items.last_mut())
                                    {
                                        content.push_str(delta);
                                    }
                                }
                            }
                            self.statusbar.streamed(delta.len());
                        }
                    }
                    "memory.recall" => {
                        if let Ok(status) = serde_json::from_value(p.clone()) {
                            self.show_memory_recall(status);
                        }
                    }
                    "subagent.progress" => {
                        if let Ok(progress) =
                            serde_json::from_value::<hermes_engine::subagents::Progress>(p.clone())
                        {
                            if let Some(old) =
                                self.subagents.iter_mut().find(|s| s.id == progress.id)
                            {
                                *old = progress;
                            } else {
                                self.subagents.push(progress);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Update::Offline(e) => {
                if matches!(self.chat.connection.as_ref().map(|c| &c.route), Some(remote::Route::Remote { .. })) {
                    if self.chat.ready { let _ = self.save_draft(); }
                    self.bots.clear_remote();
                    self.history = History::default(); self.rebuild_markdown();
                    self.approvals.clear(); self.subagents.clear(); self.sessions.clear();
                    self.chat.pending_queue.clear(); self.chat.pending=None; self.chat.pending_plugin=None; self.chat.quick_prompt=None; self.chat.submitting=false;
                    self.composer = text_editor::Content::new(); self.draft_files = attachments::DraftFiles::default();
                    self.tabs = tabs::State::default();
                    self.terminal.clear_context();
                    if let Some(current) = &mut self.current { current.title = "New chat".into(); }
                    self.chat.draft_loaded = false;
                }
                self.chat.ready = false;
                self.error(e);
            }
            Update::Renamed(result) => {
                match result {
                    Ok(title) => {
                        if let Some(current) = &mut self.current { current.title = title.clone(); }
                        for summary in &mut self.sessions {
                            if self.current.as_ref().is_some_and(|current| current.id == summary.id) {
                                summary.title = title.clone();
                            }
                        }
                        self.rename = None;
                        self.refresh_sessions();
                        self.note("Chat renamed");
                    }
                    Err(error) => self.error(format!("Could not rename chat: {error}")),
                }
            }
            Update::Controlled(result) => {
                if let Err(e) = result {
                    self.stopping = false;
                    self.error(e);
                }
            }
            Update::Submitted(id, result) => {
                self.chat.submitting = false;
                if let Err(e) = result {
                    self.error(e);
                    return Task::none();
                }
                if let Some(pending) = self.chat.pending.take()
                    && pending.id == id
                {
                    let same_files = pending.params
                        .get("attachments")
                        .cloned()
                        .unwrap_or_else(|| json!([]))
                        == json!(self.draft_files.files);
                    if pending.from_composer
                        && pending.params["text"].as_str() == Some(self.composer.text().trim())
                        && same_files
                    {
                        self.composer = text_editor::Content::new();
                        self.clear_draft_files();
                        if let Err(e) = self.save_draft() {
                            self.error(e);
                        }
                    }
                    self.fresh_draft = false;
                    if let Some(current) = &self.current {
                        self.tabs.committed(&current.id);
                    }
                    self.save_tabs();
                }
            }
        }
        followup
    }
}

fn dispatch_plugin_command(connection:Arc<remote::Connection>,session_id:String,epoch:u64,name:String,args:String)->Task<Message>{
    let target=connection.clone();let target_session=session_id.clone();
    Task::perform(async move{connection.request("slash.exec",json!({"session_id":session_id,"command":format!("/{name} {args}").trim_end()})).await},
        move |result|Message::Slash(super::slash::Action::PluginFinished(target,target_session,epoch,result)))
}

#[cfg(test)]
mod transcript_resend_tests {
    use super::*;
    use iced::futures::StreamExt;

    #[test]
    fn resends_the_original_prompt_and_preserves_the_composer() {
        crate::interaction_tests::isolated_ui_test(|| {
            tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
                let (mut app, _boot) = Hermes::new();
                let root = app.library.as_ref().unwrap().root().to_owned();
                let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
                let gateway = hermes_gateway::Gateway::start(hermes_gateway::GatewayConfig::new(&root, config.clone())).await.unwrap();
                let origin = gateway.http_url();
                connections::save_test_token(&root, &origin, gateway.token()).unwrap();
                let route = remote::Route::remote(&root, &origin, "").unwrap();
                let connection = remote::Connection::new(root, route, config.clone());

                let created = connection.request("session.create", json!({})).await.unwrap();
                let id = created["session_id"].as_str().unwrap().to_owned();
                app.current = app.library.as_ref().unwrap().list_sessions(&SessionQuery::default()).unwrap()
                    .into_iter().find(|session| session.id == id);
                assert!(app.current.is_some());
                app.config = config;
                app.chat.connection = Some(connection.clone());
                app.chat.sid = Some(id.clone());
                app.chat.ready = true;

                let prompt = "Repeat the prompt from the transcript";
                app.history.turns.push(hermes_engine::Turn {
                    attachments: Vec::new(), prompt: prompt.into(), context: String::new(),
                    model: "fixture".into(), entries: Vec::new(), status: hermes_engine::Status::Complete,
                });
                app.composer = text_editor::Content::with_text(prompt);
                let task = app.update(Message::Resend(app.run_id, 0));
                let pending = app.chat.pending.as_ref().expect("the transcript action submits a prompt");
                assert_eq!(pending.params["text"], prompt);
                assert!(!pending.from_composer);
                let mut admission = None;
                let mut stream = iced_runtime::task::into_stream(task).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while let Some(action) = stream.next().await {
                        if let iced_runtime::Action::Output(message) = action {
                            if let Message::Gateway(_, remote::Update::Submitted(_, result)) = &message {
                                let response = result.as_ref().expect("fixture gateway accepts the resend");
                                admission = response["admission_id"].as_str().map(str::to_owned);
                            }
                            let _ = app.update(message);
                        }
                    }
                }).await.expect("transcript resend did not complete");
                assert!(!app.chat.submitting);
                assert!(app.chat.pending.is_none());
                assert_eq!(app.composer.text().trim(), prompt);
                let admission = admission.expect("the gateway acknowledges the prompt with an admission ID");
                let receipt = connection.request("prompt.receipt", json!({"session_id":id,"admission_id":admission})).await.unwrap();
                assert_eq!(receipt["admission_id"], admission);
                connection.close();
                gateway.shutdown().await.unwrap();
            });
        });
    }
}
