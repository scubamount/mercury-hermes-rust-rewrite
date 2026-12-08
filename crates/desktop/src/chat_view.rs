use super::*;
use serde_json::{Value, json};

#[derive(Default)]
pub(super) struct View {
    connection: Option<Arc<remote::Connection>>,
    sid: Option<String>,
    pub detach: Option<CancellationToken>,
    pub ready: bool,
    pub(super) pause: super::reply_pause::ReplyPause,
    draft_loaded: bool,
    pub remote_projects: Vec<(String, String)>,
    pub scope: Option<String>,
    pub scopes_available: bool,
    pub roster_audience: Option<hermes_library::RosterAudience>,
    audience_available: bool,
    /// The turn the open chat is on. A terminal frame older than this one is stale.
    pub generation: u64,
    pub pending_queue: Vec<Queued>,
    pending: Option<PendingSubmission>,
    pub submitting: bool,
    pub settings_explicit: bool,
    /// The model the remote session runs, from its last snapshot; local settings do not apply to it.
    pub remote_model: Option<String>,
    pub remote_provider_kind: Option<hermes_engine::ProviderKind>,
    pub remote_options: hermes_engine::models::GenerationOptions,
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
        self.chat.pending_queue.clear(); self.chat.submitting=false; self.chat.generation=0; self.chat.terminal_status=None; self.chat.pause=Default::default(); self.chat.quick_prompt=None;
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
            if let (Some(library), remote::Route::Remote { origin, stock_base, binding, token, .. }) = (&self.library, &route) && token.is_empty() {
                if let Err(error) = gateway_oauth::forget_withdrawn(library.root(), stock_base.as_deref().unwrap_or(origin), binding) { self.error(error); }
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
    pub(super) fn sync_selected_settings(&mut self, remote_changes: Option<serde_json::Map<String, Value>>) -> Task<Message> {
        self.chat.settings_explicit = true;
        let remote = self.chat.is_remote();
        if self.chat.submitting
            || (remote && remote_changes.as_ref().is_none_or(serde_json::Map::is_empty))
            || (!remote && self.connections.config.mode != connections::Mode::Local)
        {
            return Task::none();
        }
        let Some(sid) = self.chat.sid.clone() else { return Task::none(); };
        let conn = match self.chat_connection() {
            Ok(conn) => conn,
            Err(error) => { self.error(error); return Task::none(); }
        };
        self.chat.settings_revision = self.chat.settings_revision.wrapping_add(1);
        let revision = self.chat.settings_revision;
        if let Some(changes) = remote_changes.filter(|_| remote) {
            let epoch = self.run_id;
            self.note("Applying chat settings…");
            return Task::perform(async move { conn.configure_remote_options(&sid, &changes).await },
                move |result| Message::Gateway(epoch, remote::Update::Configured(revision, result)));
        }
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
            let scope = if secondary_session().is_some() { super::WindowScope::from_args(std::env::args()) } else { super::WindowScope::default() };
            if let Some(mut summary) = selected
                .and_then(|id| remote::remote_summary(root, &view_key, &json!({"id":id})))
            {
                summary.project_id = scope.project;
                summary.roster_audience = scope.roster;
                self.chat.scope = summary.project_id.clone();
                self.chat.roster_audience = summary.roster_audience.clone();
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
        self.chat.tasks.push(conn.watch(sid, self.run_id, detach, self.stream_mode.subscribe()));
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
        if let remote::Route::Remote { origin, binding, tls_ca, tls_pin, .. } = &route {
            let stale: Vec<_> = self.gateway_pool.keys().filter(|key| {
                key.auth_origin() == route.auth_origin() && **key != route && matches!(
                    key, remote::Route::Remote { origin: old, binding: old_binding, tls_ca: old_ca, tls_pin: old_pin, .. }
                        if old == origin || old_binding != binding || old_ca != tls_ca || old_pin != tls_pin
                )
            }).cloned().collect();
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
        self.chat.pause = Default::default();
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
        // An open Files pane follows the chat to its project instead of going blank.
        let files_open = self.right_pane == Some(RightPane::Files);
        let files = self.files.reset(if files_open { self.workspace() } else { None });
        if files_open { self.chat.tasks.push(files.map(Message::Files)); }
        let _ = self.git.reset(None);
        self.sync_terminal_context();
        self.screen = Screen::Chat;
        let detach = CancellationToken::new();
        self.chat.detach = Some(detach.clone());
        self.chat.sid = Some(sid.clone());
        self.chat.tasks.push(conn.watch(sid, self.run_id, detach, self.stream_mode.subscribe()));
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
        self.chat.pending_queue.clear(); self.chat.submitting=false; self.chat.generation=0; self.chat.terminal_status=None; self.chat.pause=Default::default(); self.chat.quick_prompt=None;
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
        self.chat.pending_queue.clear();self.chat.submitting=false;self.chat.generation=0;self.chat.terminal_status=None; self.chat.pause=Default::default();self.chat.quick_prompt=None;self.fresh_draft=false;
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
                let key = if conn.route.is_stock() { "stored_session_id" } else { "session_id" };
                created[key]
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
        if conn.route.is_stock() {
            if self.connections.stock_profiles.is_empty() {
                let profiles = conn.clone();
                self.chat.tasks.push(Task::perform(
                    async move { profiles.stock_profiles().await },
                    move |result| Message::Gateway(epoch, remote::Update::StockProfiles(result)),
                ));
            }
        } else if matches!(&conn.route, remote::Route::Remote { .. }) {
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
    pub fn answer_gateway(&self, prompt: String, generation: u64, yes: bool) -> Task<Message> {
        if !self
            .approvals
            .iter()
            .any(|a| a.call.id == prompt && a.generation == generation)
        {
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
        if !self.chat.ready && !self.chat.pause.active() {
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
        let hold = self.chat.pause.active().then(|| {
            self.chat.pause.hold(self.chat.detach.clone().unwrap_or_default())
        });
        if hold.is_some() { self.note("Message held until the reply finishes continuing."); }
        let epoch = self.run_id;
        Task::perform(
            async move {
                let result = async {
                if let Some(hold) = hold { hold.await?; }
                if matches!(&conn.route, remote::Route::Remote { .. }) && !files.is_empty() {
                    use base64::{Engine, engine::general_purpose::STANDARD};
                    let mut refs = Vec::with_capacity(files.len());
                    for file in files {
                        let bytes = file.data(&directory).map_err(|e| format!("Could not stage {}: {e}", file.name))?;
                        let upload = conn.request("file.attach", json!({"session_id":params["session_id"],
                            "name":file.name, "data_url":format!("data:{};base64,{}", file.media_type, STANDARD.encode(bytes))})).await?;
                        if conn.route.is_stock() {
                            append_stock_attachment(&mut params, &upload)?;
                        } else {
                            refs.push(upload.get("attachment").cloned().ok_or("Gateway returned no staged attachment reference")?);
                        }
                    }
                    if conn.route.is_stock() {
                        params.as_object_mut().unwrap().remove("attachments");
                    } else {
                        params["attachments"] = Value::Array(refs);
                    }
                }
                if local { conn.submit_selected(&sid, params, &provider, &options, selection, explicit).await }
                else { conn.request("prompt.submit", params).await }
            }.await;
                (id, result)
            },
            move |(id, result)| Message::Gateway(epoch, remote::Update::Submitted(id, result)),
        )
    }
    fn append_streamed_text(&mut self, frames: &[Value]) {
        let Some(turn) = self.history.turns.last_mut().filter(|turn| turn.status == hermes_engine::Status::Running) else { return };
        if !matches!(turn.entries.last(), Some(Entry::Assistant { calls, .. }) if calls.is_empty()) {
            turn.entries.push(Entry::Assistant { continuation: None, text: String::new(), calls: vec![] });
            if let Some(items) = self.rendered.last_mut() { items.push(Some(markdown::Content::parse(""))); }
        }
        let Some(Entry::Assistant { text, .. }) = turn.entries.last_mut() else { return };
        let start = text.len();
        let mut offset = text.encode_utf16().count() as u64;
        for frame in frames {
            let payload = &frame["payload"];
            if payload["offset"].as_u64().is_some_and(|n| n != offset) { continue; }
            if let Some(delta) = payload["text"].as_str() {
                text.push_str(delta);
                offset += delta.encode_utf16().count() as u64;
            }
        }
        if start != text.len() {
            let suffix = &text[start..];
            if let Some(Some(content)) = self.rendered.last_mut().and_then(|items| items.last_mut()) {
                content.push_str(suffix);
            }
            self.statusbar.streamed(suffix.len());
        }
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
                self.chat.pending_queue.clear(); self.chat.submitting=false; self.chat.generation=0; self.chat.terminal_status=None; self.chat.pause=Default::default(); self.chat.quick_prompt=None;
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
                    Ok(snapshot) => {
                        if self.chat.is_remote()
                            && let Ok(options) = serde_json::from_value(snapshot["info"]["generation_options"].clone())
                        {
                            self.chat.remote_options = options;
                        }
                        self.note("Chat settings applied");
                    }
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
                let Ok(rows) = result else {
                    if let Err(e) = result {
                        if e.contains("TLS_CERT_REQUIRED:") || !self.chat.is_remote() || self.chat.connected() {
                            self.error(e);
                        }
                    }
                    return Task::none();
                };
                if self.chat.is_remote() && !self.chat.connected() { return Task::none(); }
                let Some(library) = &self.library else {
                    return Task::none();
                };
                if let Some(remote::Route::Remote { .. }) =
                    self.chat.connection.as_ref().map(|c| &c.route)
                {
                    self.chat.audience_available = rows["audience_available"] == true;
                    self.chat.scopes_available = rows["project_scope_available"] == true && self.chat.audience_available;
                    let stock = self.chat.connection.as_ref().is_some_and(|conn| conn.route.is_stock());
                    let search = self.search.trim().to_lowercase();
                    let sessions: Vec<_> = rows["sessions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|row| !self.chat.audience_available || remote::in_project_scope(row,None)
                            || row["project_id"].as_str().is_some_and(|id| remote::in_project_scope(row,Some(id))))
                        .filter(|row| match (stock, search.as_str()) {
                            (true, query) if !query.is_empty() => [row["title"].as_str(), row["preview"].as_str()]
                                .into_iter().flatten().any(|text| text.to_lowercase().contains(query)),
                            _ => true,
                        })
                        .filter_map(|row| remote::remote_summary(library.root(), &self.chat.connection.as_ref().unwrap().route.view_key().unwrap(), row))
                        .collect();
                    if self.chat.scopes_available {
                        for id in sessions.iter().filter_map(|s| s.project_id.as_ref()) {
                            if !self.chat.remote_projects.iter().any(|(known, _)| known == id) { self.chat.remote_projects.push((id.clone(), format!("Project {}", id.chars().take(8).collect::<String>()))); }
                        }
                        self.sessions = remote::scoped_sessions(sessions, self.chat.scope.as_deref());
                    } else { self.chat.scope = None; self.sessions = sessions; }
                    if stock {
                        self.sessions.retain(|session| match self.archive_filter {
                            ArchiveFilter::Active => !session.archived,
                            ArchiveFilter::Archived => session.archived,
                            ArchiveFilter::All => true,
                        });
                    }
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
            Update::StockProfiles(result) => match result {
                Ok(profiles) => self.connections.stock_profiles = profiles,
                Err(error) if self.chat.connected() => self.error(error),
                Err(_) => {}
            },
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
                if let Some(tasks) = snapshot["delegations"].as_array() {
                    self.subagents = tasks.iter().filter_map(|task| {
                        serde_json::from_value::<hermes_engine::subagents::Progress>(task.clone()).ok()
                    }).collect();
                }
                if self.chat.is_remote() {
                    self.chat.remote_model = snapshot["info"]["model"].as_str()
                        .filter(|model| !model.is_empty()).map(str::to_owned);
                    self.chat.remote_provider_kind = serde_json::from_value(snapshot["info"]["provider_kind"].clone()).ok();
                    self.chat.remote_options = serde_json::from_value(snapshot["info"]["generation_options"].clone()).unwrap_or_default();
                }
                let mut keep_typed = false;
                if !self.chat.draft_loaded && matches!(self.chat.connection.as_ref().map(|c| &c.route), Some(remote::Route::Remote { .. })) {
                    // Text typed while the chat was connecting is newer than the saved draft, and
                    // autosave skipped it, so it stays and is saved now.
                    let typed = !self.composer.text().trim().is_empty();
                    if let Some(current) = &self.current && !typed {
                        let draft = std::fs::read_to_string(current.directory.join("draft.txt")).unwrap_or_default();
                        self.composer = text_editor::Content::with_text(&draft);
                    }
                    if let Some(current) = &self.current {
                        self.draft_files = attachments::DraftFiles::load(&current.directory).unwrap_or_default();
                    }
                    self.chat.draft_loaded = true;
                    keep_typed = typed;
                }
                let mut history = match remote::history(&snapshot) {
                    Ok(h) => h,
                    Err(e) => {
                        self.error(e);
                        return Task::none();
                    }
                };
                self.chat.ready = true;
                if keep_typed && let Err(error) = self.save_draft() { self.error(error); }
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
                self.chat.pause.snapshot(self.chat.generation, self.running);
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
                self.fresh_draft = self.history.turns.is_empty() && !self.running;
                self.refresh_archived_availability();
                if let Some(prompt) = self.chat.quick_prompt.take() {
                    self.composer = text_editor::Content::with_text(&prompt);
                    return self.send();
                }
            }
            Update::Deltas(frames) => self.append_streamed_text(&frames),
            Update::Event(frame) => {
                let p = &frame["payload"];
                match frame["type"].as_str().unwrap_or_default() {
                    "message.start" => self.chat.pause.started(),
                    "message.complete" => {
                        let generation = remote::frame_generation(&frame, self.chat.generation);
                        if generation >= self.chat.generation
                            && let Some(status) = remote::terminal_status(p)
                        {
                            if self.chat.terminal_status.as_ref().is_none_or(|(cached, _)| generation >= *cached) {
                                self.chat.terminal_status = Some((generation, status.clone()));
                                self.chat.pause.completed(status == hermes_engine::Status::Interrupted && p["paused"] == true, frame["execution_generation"].as_u64());
                            }
                            if generation != self.chat.generation {
                                return Task::none();
                            }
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
                    // A steer or redirect closes the streamed segment; the engine records it as a user
                    // entry, and the reply that follows restarts its offsets in a new assistant entry.
                    "message.correction" => {
                        if let Some(turn) = self.history.turns.last_mut()
                            .filter(|t| t.status == hermes_engine::Status::Running)
                        {
                            turn.entries.push(Entry::User { text: p["text"].as_str().unwrap_or_default().into() });
                            if let Some(items) = self.rendered.last_mut() {
                                items.push(None);
                            }
                        }
                    }
                    "message.delta" => self.append_streamed_text(std::slice::from_ref(&frame)),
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
                    self.chat.pending_queue.clear(); self.chat.pending_plugin=None; self.chat.quick_prompt=None;
                    if !self.chat.pause.active() { self.chat.pending=None; self.chat.submitting=false; }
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

fn append_stock_attachment(params: &mut Value, upload: &Value) -> Result<(), String> {
    let reference = upload["ref_text"].as_str().filter(|reference| !reference.is_empty())
        .ok_or("Gateway returned no staged attachment reference")?;
    let text = params["text"].as_str().unwrap_or_default();
    params["text"] = json!(format!("{text}\n{reference}"));
    Ok(())
}

#[cfg(test)]
mod transcript_resend_tests {
    use super::*;
    use iced::futures::StreamExt;

    #[test]
    fn paced_deltas_respect_utf16_offsets_and_correction_boundaries() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            app.history.turns.push(hermes_engine::Turn {
                prompt: "question".into(), context: String::new(), model: "fixture".into(),
                attachments: vec![], entries: vec![], status: hermes_engine::Status::Running,
            });
            app.rebuild_markdown();
            let chunk = |offset, text| json!({"payload":{"offset":offset,"text":text}});
            let _ = app.gateway_update(remote::Update::Deltas(vec![chunk(0, "🌒"), chunk(1, "stale"), chunk(2, " reply")]));
            assert_eq!(app.statusbar.streamed_bytes(), "🌒 reply".len());
            let _ = app.gateway_update(remote::Update::Event(json!({"type":"message.correction","payload":{"text":"update"}})));
            let _ = app.gateway_update(remote::Update::Deltas(vec![chunk(0, "new")]));
            let entries = &app.history.turns.last().unwrap().entries;
            assert!(matches!(&entries[..], [Entry::Assistant { text: first, .. }, Entry::User { text: correction }, Entry::Assistant { text: next, .. }]
                if first == "🌒 reply" && correction == "update" && next == "new"));
        });
    }

    #[test]
    fn the_first_remote_session_list_can_request_certificate_trust() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let origin = "https://stock-gateway.example";
            app.connections.config.mode = crate::connections::Mode::Remote;
            app.connections.config.url = origin.into();
            crate::gateway_oauth::save_stock_fixture_login(&root, origin);
            app.refresh_gateway_route();
            assert!(app.chat.is_remote() && !app.chat.connected());

            crate::tls_trust::save_pending(&root, origin, "fixture-fingerprint", b"fixture-cert").unwrap();
            let _ = app.gateway_update(remote::Update::Listed(Err(format!("TLS_CERT_REQUIRED:{origin}"))));
            assert!(app.tls_prompt.is_some());
            let _ = app.update(Message::Tls(crate::tls_prompt::Action::Accept));
            assert_eq!(crate::tls_trust::pin(&root, origin).as_deref(), Some(b"fixture-cert".as_slice()));
        });
    }

    #[test]
    fn stock_attachments_require_a_reference_and_keep_the_prompt_text() {
        let mut params = json!({"text":"Summarize"});
        assert!(append_stock_attachment(&mut params, &json!({"ref_text":""})).is_err());
        assert!(append_stock_attachment(&mut params, &json!({"attachment":{}})).is_err());
        assert_eq!(params["text"], "Summarize");
        append_stock_attachment(&mut params, &json!({"ref_text":"@file:one.txt"})).unwrap();
        append_stock_attachment(&mut params, &json!({"ref_text":"@file:two.txt"})).unwrap();
        assert_eq!(params["text"], "Summarize\n@file:one.txt\n@file:two.txt");
    }

    #[test]
    fn stock_profile_selection_keeps_sibling_connections_until_the_sign_in_changes() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let base = "https://cloud.example";
            let other = "https://unrelated.example";
            let stock = |origin: &str, dashboard: &str, binding: &str| remote::Route::Remote {
                origin: origin.into(), stock_base: Some(dashboard.into()), token: String::new(),
                binding: binding.into(), tls_ca: None, tls_pin: None,
            };
            let default = stock(base, base, "first");
            let worker = stock(&format!("{base}/p/worker"), base, "first");
            let unrelated = stock(other, other, "first");
            let first = app.pooled_gateway(root.clone(), default.clone());
            app.pooled_gateway(root.clone(), worker.clone());
            let separate = app.pooled_gateway(root.clone(), unrelated.clone());
            assert!(Arc::ptr_eq(&app.pooled_gateway(root.clone(), default.clone()), &first));
            assert!(app.gateway_pool.contains_key(&worker));

            let renewed = stock(base, base, "second");
            app.pooled_gateway(root.clone(), renewed.clone());
            assert!(!app.gateway_pool.contains_key(&default));
            assert!(!app.gateway_pool.contains_key(&worker));
            let new_worker = stock(&format!("{base}/p/worker"), base, "second");
            app.pooled_gateway(root.clone(), new_worker.clone());
            let sibling = "https://another.example";
            app.pooled_gateway(root, stock(sibling, sibling, "different"));
            assert!(app.gateway_pool.contains_key(&new_worker));
            assert!(app.gateway_pool.contains_key(&renewed));

            let _ = app.update(Message::Connection(connections::Action::GatewaySignedOut(
                format!("{base}/"), Ok(()),
            )));
            assert!(!app.gateway_pool.contains_key(&new_worker));
            assert!(!app.gateway_pool.contains_key(&renewed));
            assert!(Arc::ptr_eq(&app.gateway_pool[&unrelated], &separate));
        });
    }

    #[test]
    fn stock_chat_lists_use_local_search_and_report_errors_after_connecting() {
        use axum::{Json, Router, extract::WebSocketUpgrade, routing::{get, post}};

        crate::interaction_tests::isolated_ui_test(|| {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let origin = format!("http://{}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    let router = Router::new()
                        .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
                        .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                            ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                                while socket.recv().await.is_some() {}
                            })
                        }));
                    axum::serve(listener, router).await.unwrap();
                });
                let (mut app, _) = Hermes::new();
                app.banner = None;
                let _ = app.gateway_update(remote::Update::Listed(Err("Local listing failed".into())));
                assert_eq!(app.banner.take().unwrap().text, "Local listing failed");

                let root = app.library.as_ref().unwrap().root().to_owned();
                gateway_oauth::save_stock_fixture_login(&root, &origin);
                app.connections.config.mode = connections::Mode::Remote;
                app.connections.config.url.clone_from(&origin);
                app.refresh_gateway_route();
                app.banner = None;
                let _ = app.gateway_update(remote::Update::Listed(Err("Remote not ready".into())));
                let _ = app.gateway_update(remote::Update::StockProfiles(Err("Profiles not ready".into())));
                assert!(app.banner.is_none());

                let connection = app.chat.connection().unwrap();
                connection.connect().await.unwrap();
                let _ = app.gateway_update(remote::Update::Listed(Err("Remote listing failed".into())));
                assert_eq!(app.banner.take().unwrap().text, "Remote listing failed");
                let _ = app.gateway_update(remote::Update::StockProfiles(Err("Profile listing failed".into())));
                assert_eq!(app.banner.take().unwrap().text, "Profile listing failed");
                let rows = json!({"sessions":[
                    {"id":"title","title":"Matching KEY"},
                    {"id":"preview","title":"Other","preview":"the key is here","archived":true},
                    {"id":"ordinary","title":"Other"},
                    {"id":"missing"}
                ]});
                app.chat.creating = true;
                app.search = " KEY ".into();
                for (filter, expected) in [
                    (ArchiveFilter::Active, vec!["title"]),
                    (ArchiveFilter::Archived, vec!["preview"]),
                    (ArchiveFilter::All, vec!["title", "preview"]),
                ] {
                    app.archive_filter = filter;
                    let _ = app.gateway_update(remote::Update::Listed(Ok(rows.clone())));
                    assert_eq!(app.sessions.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), expected);
                }
                app.search.clear();
                let _ = app.gateway_update(remote::Update::Listed(Ok(rows.clone())));
                assert_eq!(app.sessions.len(), 4);
                assert!(app.sessions.iter().any(|row| row.id == "missing"));

                let native = remote::Connection::new(root, remote::Route::Remote {
                    origin, stock_base: None, token: "native-fixture".into(),
                    binding: "native".into(), tls_ca: None, tls_pin: None,
                }, Config::default());
                native.connect().await.unwrap();
                app.chat.connection = Some(native.clone());
                app.search = "unmatched".into();
                app.archive_filter = ArchiveFilter::Active;
                let _ = app.gateway_update(remote::Update::Listed(Ok(rows)));
                assert_eq!(app.sessions.len(), 4, "the native server controls its own filtering");
                native.close();
                connection.close();
                server.abort();
            });
        });
    }

    #[test]
    fn reply_pause_events_follow_the_gateway_and_drop_with_the_chat() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let event = |kind: &str, payload: Value| remote::Update::Event(json!({"type": kind, "payload": payload, "execution_generation": 1}));
            let _ = app.gateway_update(event("message.complete", json!({"status": "interrupted"})));
            assert!(!app.chat.pause.active(), "a real stop is not a pause");
            let _ = app.gateway_update(event("message.complete", json!({"status": "interrupted", "paused": true})));
            assert!(app.chat.pause.active());
            let _ = app.gateway_update(event("message.start", json!({})));
            let _ = app.gateway_update(event("message.complete", json!({"status": "complete"})));
            assert!(!app.chat.pause.active(), "the continuation finished");

            app.chat.pause.completed(true, Some(1));
            app.chat.ready = false;
            let _ = app.submit_gateway_prompt("held".into(), false);
            let waiting = |app: &Hermes| app.banner.as_ref().is_some_and(|banner| banner.text.contains("Wait for the chat to connect"));
            assert!(!waiting(&app), "a paused chat holds the send");
            app.chat.pause = Default::default();
            let _ = app.submit_gateway_prompt("early".into(), false);
            assert!(waiting(&app));

            let root = app.library.as_ref().unwrap().root().to_owned();
            app.connections.config.mode = crate::connections::Mode::Remote;
            let origin = "http://127.0.0.1:1";
            app.connections.config.url = origin.into();
            crate::connections::save_test_token(&root, origin, "test-token").unwrap();
            app.refresh_gateway_route();
            let view_key = remote::Route::remote(&root, origin, "").unwrap().view_key().unwrap();
            let summary = remote::remote_summary(&root, &view_key, &json!({"id":"remote-a"})).unwrap();
            app.open_gateway_chat(summary.clone());
            app.chat.pending = Some(PendingSubmission { id: "held".into(), params: json!({}), from_composer: true });
            app.chat.pause.completed(true, Some(1));
            let _ = app.gateway_update(remote::Update::Offline("restarting".into()));
            assert!(app.chat.pending.is_some(), "a held message survives the gateway restart");
            app.chat.pause = Default::default();
            let _ = app.gateway_update(remote::Update::Offline("gone".into()));
            assert!(app.chat.pending.is_none());

            let group = hermes_library::RosterAudience::Group { group_id: "g1".into() };
            app.open_gateway_chat(summary.clone());
            app.chat.pause.completed(true, Some(1));
            app.open_remote_roster(hermes_library::SessionSummary { id: "group-chat".into(), roster_audience: Some(group.clone()), ..summary });
            assert_eq!(app.chat.roster_audience, Some(group));
            assert!(!app.chat.pause.active());
            app.chat.pause.completed(true, Some(1));
            app.close_deleted_roster();
            assert!(app.chat.roster_audience.is_none());
            assert!(!app.chat.pause.active());
        });
    }

    #[test]
    fn a_late_completion_cannot_settle_the_next_turn() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            app.chat.generation = 7;
            app.running = true;
            app.history.turns.push(hermes_engine::Turn {
                prompt: "next prompt".into(),
                context: String::new(),
                model: "fixture".into(),
                attachments: vec![],
                entries: vec![],
                status: hermes_engine::Status::Running,
            });
            let verdict = |generation, status, text| remote::Update::Event(json!({
                "type": "message.complete",
                "execution_generation": generation,
                "payload": { "status": status, "text": text, "error": text },
            }));
            let _ = app.gateway_update(verdict(json!(6), "error", "old turn failed"));
            assert_eq!(app.history.turns[0].status, hermes_engine::Status::Running);
            assert!(app.chat.terminal_status.is_none());

            let _ = app.gateway_update(verdict(json!(8), "complete", "a newer reply"));
            assert_eq!(app.history.turns[0].status, hermes_engine::Status::Running);
            assert_eq!(app.chat.terminal_status, Some((8, hermes_engine::Status::Complete)));

            let _ = app.gateway_update(verdict(json!(7), "complete", "HTTP 200 OK"));
            assert_eq!(app.history.turns[0].status, hermes_engine::Status::Complete);
            assert_eq!(app.chat.terminal_status, Some((8, hermes_engine::Status::Complete)));

            // Older gateways may omit the execution generation on a terminal frame.
            app.chat.generation = 9;
            let _ = app.gateway_update(verdict(Value::Null, "interrupted", ""));
            assert_eq!(app.history.turns[0].status, hermes_engine::Status::Interrupted);
            assert_eq!(app.chat.terminal_status, Some((9, hermes_engine::Status::Interrupted)));
        });
    }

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

#[cfg(test)]
mod remote_settings_tests {
    use super::*;
    use iced::futures::StreamExt;

    /// A remote chat that is not connected: the route is remote, nothing is listening.
    fn offline_remote_chat(app: &mut Hermes) -> SessionSummary {
        let root = app.library.as_ref().unwrap().root().to_owned();
        app.connections.config.mode = connections::Mode::Remote;
        let origin = "http://127.0.0.1:1";
        app.connections.config.url = origin.into();
        connections::save_test_token(&root, origin, "test-token").unwrap();
        app.refresh_gateway_route();
        let view_key = remote::Route::remote(&root, origin, "").unwrap().view_key().unwrap();
        let summary = remote::remote_summary(&root, &view_key, &json!({"id":"remote-a"})).unwrap();
        app.open_gateway_chat(summary.clone());
        summary
    }

    fn snapshot() -> remote::Update {
        remote::Update::Snapshot(json!({"messages":[],"info":{"model":"remote-model"},"running":false}))
    }

    #[test]
    fn a_draft_typed_while_a_remote_chat_connects_survives_its_first_snapshot() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let chat = offline_remote_chat(&mut app);
            std::fs::create_dir_all(&chat.directory).unwrap();
            std::fs::write(chat.directory.join("draft.txt"), "saved draft").unwrap();
            app.composer = text_editor::Content::with_text("typed while connecting");
            let _ = app.gateway_update(snapshot());
            assert_eq!(app.composer.text().trim(), "typed while connecting");
            assert_eq!(std::fs::read_to_string(chat.directory.join("draft.txt")).unwrap(), "typed while connecting");
            app.composer = text_editor::Content::with_text("a later edit");
            let _ = app.gateway_update(snapshot());
            assert_eq!(app.composer.text().trim(), "a later edit", "later snapshots leave the editor alone");
            app.composer = text_editor::Content::new();
            std::fs::write(chat.directory.join("draft.txt"), "stale draft").unwrap();
            let _ = app.gateway_update(snapshot());
            assert_eq!(app.composer.text().trim(), "", "an editor emptied after loading stays empty");

            app.open_gateway_chat(chat.clone());
            app.composer = text_editor::Content::new();
            std::fs::write(chat.directory.join("draft.txt"), "saved draft").unwrap();
            app.chat.ready = false; app.chat.draft_loaded = false;
            let _ = app.gateway_update(snapshot());
            assert_eq!(app.composer.text().trim(), "saved draft", "an empty editor takes the saved draft");
        });
    }

    #[test]
    fn a_new_remote_window_uses_the_chosen_chats_scope() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let mut selected = offline_remote_chat(&mut app);
            app.chat.scope = Some("current-project".into());
            app.chat.roster_audience = Some(hermes_library::RosterAudience::Group { group_id: "current-group".into() });
            selected.project_id = Some("chosen-project".into());
            app.sessions = vec![selected.clone()];
            assert_eq!(app.window_scope(&selected.id), WindowScope { project: selected.project_id, roster: None });
            app.sessions[0].project_id = None;
            assert_eq!(app.window_scope(&selected.id), WindowScope::default());
        });
    }

    #[test]
    fn the_remote_catalog_drives_context_and_the_reasoning_menu_handles_no_efforts() {
        crate::interaction_tests::isolated_ui_test(|| {
            use iced::keyboard::{self, key::Named};
            let (mut app, _boot) = Hermes::new();
            offline_remote_chat(&mut app);
            let _ = app.gateway_update(snapshot());
            app.config.model = "local-model".into();
            app.chat.remote_provider_kind = Some(hermes_engine::ProviderKind::Auto);
            app.models.catalog = vec![
                hermes_engine::models::Model { id: "local-model".into(), context_length: Some(8_000), ..Default::default() },
                hermes_engine::models::Model {
                    id: "remote-model".into(), context_length: Some(32_000),
                    supported_parameters: vec!["reasoning_effort".into()],
                    reasoning_efforts: vec!["none".into()],
                    ..Default::default()
                },
            ];
            assert_eq!(app.context_window(), Some(32_000));
            app.models.catalog[1].context_length = Some(0);
            assert_eq!(app.context_window(), None);

            app.chat.remote_options.reasoning_effort = Some("ultra".into());
            assert_eq!(reasoning::label(&app), "Ultra→Max");
            app.chat.remote_provider_kind = Some(hermes_engine::ProviderKind::CliProxyApi);
            assert_eq!(app.composer_config().kind, hermes_engine::ProviderKind::CliProxyApi);
            assert_eq!(reasoning::label(&app), "Ultra");
            app.chat.remote_options.reasoning_effort = Some("high".into());
            assert_eq!(reasoning::label(&app), "High");
            app.chat.remote_options.reasoning_effort = None;
            assert_eq!(reasoning::effective(&app), "default");
            app.chat.remote_provider_kind = Some(hermes_engine::ProviderKind::Auto);
            assert_eq!(reasoning::effective(&app), "medium");

            assert!(reasoning::supports(&app));
            app.reasoning.anchor = Some(iced::Rectangle::default());
            let press = |named| {
                let key = keyboard::Key::Named(named);
                keyboard::Event::KeyPressed {
                    key: key.clone(), modified_key: key,
                    physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
                    location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(),
                    text: None, repeat: false,
                }
            };
            let task = reasoning::keyboard(&mut app, &press(Named::Enter)).unwrap();
            assert!(iced_runtime::task::into_stream(task).is_none());
            let _ = reasoning::keyboard(&mut app, &press(Named::Escape));
            assert!(app.reasoning.anchor.is_none());
        });
    }

    #[test]
    fn remote_chat_settings_describe_and_change_the_remote_session() {
        crate::interaction_tests::isolated_ui_test(|| {
            tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
                let (mut app, _boot) = Hermes::new();
                let root = app.library.as_ref().unwrap().root().to_owned();
                let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "remote-model".into(), api_key: String::new(), ..Default::default() };
                let gateway = hermes_gateway::Gateway::start(hermes_gateway::GatewayConfig::new(&root, config.clone())).await.unwrap();
                let origin = gateway.http_url();
                connections::save_test_token(&root, &origin, gateway.token()).unwrap();
                let connection = remote::Connection::new(root, remote::Route::remote(&app.library.as_ref().unwrap().root().to_owned(), &origin, "").unwrap(), config.clone());
                let id = connection.request("session.create", json!({})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
                app.connections.config.mode = connections::Mode::Remote;
                app.connections.config.url = origin.clone();
                app.config = Config { model: "local-model".into(), ..config };
                app.chat.connection = Some(connection.clone());
                app.chat.sid = Some(id.clone());
                app.chat.draft_loaded = true;
                let resume = || connection.request("session.resume", json!({"session_id": id}));
                let initial = resume().await.unwrap();
                connection.request("session.mutate", json!({
                    "session_id": id, "operation": "model",
                    "request_id": "configure-remote-fixture",
                    "expected_revision": initial["revision"],
                    "expected_generation": initial["execution_generation"],
                    "payload": {"model":"remote-model","generation_options":{"temperature":0.25,"fast":true}},
                })).await.unwrap();
                let _ = app.gateway_update(remote::Update::Snapshot(resume().await.unwrap()));
                assert_eq!(app.chat.remote_model.as_deref(), Some("remote-model"));
                assert_eq!(app.composer_config().model, "remote-model", "the composer names the model the gateway runs");
                assert_eq!(app.composer_config().base_url, app.config.base_url);

                let revision = app.chat.settings_revision;
                app.running = true;
                let _ = app.update(Message::Models(models::Action::ResetOptions));
                assert_eq!(app.chat.settings_revision, revision);
                app.running = false;

                let changes = || json!({"max_output_tokens":77}).as_object().unwrap().clone();
                app.chat.submitting = true;
                app.banner = None;
                let _ = app.sync_selected_settings(Some(changes()));
                assert!(app.banner.is_none(), "nothing is applied while a prompt is being acknowledged");
                app.chat.submitting = false;
                assert!(iced_runtime::task::into_stream(app.sync_selected_settings(None)).is_none());
                app.models.catalog = vec![hermes_engine::models::Model {
                    id: "local-model".into(), name: "Local model".into(),
                    supported_parameters: vec!["max_completion_tokens".into(), "reasoning".into()],
                    ..Default::default()
                }];
                let _ = app.update(Message::Models(models::Action::MaxOutput("77".into())));
                let task = app.update(Message::Models(models::Action::SaveOptions));
                let mut stream = iced_runtime::task::into_stream(task).expect("the change goes to the gateway");
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
                }
                assert_eq!(app.banner.as_ref().map(|banner| banner.text.as_str()), Some("Chat settings applied"));
                let info = &resume().await.unwrap()["info"];
                assert_eq!(info["generation_options"]["max_output_tokens"], 77);
                assert_eq!(info["generation_options"]["temperature"], 0.25);
                assert_eq!(info["generation_options"]["fast"], true);
                assert_eq!(info["generation_options"]["reasoning_object"], false);
                assert_eq!(info["generation_options"]["max_completion_tokens"], false);
                assert_eq!(info["model"], "remote-model", "the remote session keeps its own model");

                app.models.catalog = vec![hermes_engine::models::Model {
                    id: "remote-model".into(), name: "Gateway model".into(),
                    supported_parameters: vec!["reasoning".into(), "service_tier".into()],
                    ..Default::default()
                }];
                app.reasoning.anchor = Some(iced::Rectangle::default());
                let task = reasoning::update(&mut app, reasoning::Action::Pick("high"));
                let mut stream = iced_runtime::task::into_stream(task).expect("the remote reasoning menu applies a setting");
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
                }
                let info = &resume().await.unwrap()["info"];
                assert_eq!(info["generation_options"]["reasoning_effort"], "high");
                assert_eq!(info["generation_options"]["reasoning_object"], true);
                assert_eq!(info["generation_options"]["temperature"], 0.25);
                assert_eq!(info["generation_options"]["max_output_tokens"], 77);
                assert!(app.models.options.reasoning_effort.is_none());
                assert_eq!(reasoning::label(&app), "High");

                let task = reasoning::update(&mut app, reasoning::Action::Fast);
                let mut stream = iced_runtime::task::into_stream(task).expect("the gateway supports fast mode");
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
                }
                let options = &resume().await.unwrap()["info"]["generation_options"];
                assert_eq!(options["fast"], false);
                assert_eq!(options["reasoning_effort"], "high");
                assert_eq!(options["temperature"], 0.25);

                let task = app.update(Message::Models(models::Action::ResetOptions));
                let mut stream = iced_runtime::task::into_stream(task).expect("defaults apply to the gateway session");
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action { let _ = app.update(message); }
                }
                let info = &resume().await.unwrap()["info"];
                let options = &info["generation_options"];
                assert_eq!(info["model"], "remote-model");
                assert!(options["temperature"].is_null());
                assert!(options["max_output_tokens"].is_null());
                assert!(options["reasoning_effort"].is_null());
                assert_eq!(options["reasoning_object"], true);
                connection.close();
                gateway.shutdown().await.unwrap();

                // A local chat in local mode applies its settings through the local gateway.
                app.chat.connection = None;
                app.connections.config.mode = connections::Mode::Local;
                app.banner = None;
                let _ = app.sync_selected_settings(None);
                assert!(app.banner.is_some());
            });
        });
    }

    #[test]
    fn a_local_settings_draft_leaves_the_session_alone_until_settings_are_saved() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Hermes::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            app.config.kind = hermes_engine::ProviderKind::Auto;
            app.config.base_url = "http://127.0.0.1:1/v1".into();
            app.config.api_key.clear();
            app.connections.config.mode = connections::Mode::Local;
            app.chat.connection = Some(remote::Connection::new(root, remote::Route::Local, app.config.clone()));
            app.chat.sid = Some("local-chat".into());
            app.chat.settings_explicit = false;

            let current = app.config.model.clone();
            let _ = app.update(Message::Model(current));
            assert!(!app.chat.settings_explicit);
            let _ = app.update(Message::Model("draft-model".into()));
            assert!(app.chat.settings_explicit);
            assert_eq!(app.chat.settings_revision, 0);

            app.models.catalog = vec![hermes_engine::models::Model {
                id: "draft-model".into(), supported_parameters: vec!["max_tokens".into()],
                ..Default::default()
            }];
            let _ = app.update(Message::Models(models::Action::MaxOutput("70".into())));
            assert_eq!(app.chat.settings_revision, 0);
            let _ = app.update(Message::Models(models::Action::SaveOptions));
            assert_eq!(app.chat.settings_revision, 1);
            let _ = app.update(Message::SaveProvider);
            assert_eq!(app.chat.settings_revision, 2);
        });
    }
}
