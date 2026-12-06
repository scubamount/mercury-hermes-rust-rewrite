//! Drive the normal Desktop bootstrap, Send, Approve and Close handlers without a display.
use super::*;
use iced::futures::StreamExt;
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};

struct FixtureProcess(std::process::Child);
impl Drop for FixtureProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) struct Window {
    pub(crate) app: Hermes,
    tx: tokio::sync::mpsc::UnboundedSender<Message>,
    rx: tokio::sync::mpsc::UnboundedReceiver<Message>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Window {
    fn new() -> Self {
        let (app, boot) = Hermes::new();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut window = Self {
            app,
            tx,
            rx,
            tasks: vec![],
        };
        window.schedule(boot);
        window
    }
    pub(crate) fn schedule(&mut self, task: Task<Message>) {
        if let Some(mut stream) = iced_runtime::task::into_stream(task) {
            let tx = self.tx.clone();
            self.tasks.retain(|task| !task.is_finished());
            self.tasks.push(tokio::spawn(async move {
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action
                        && tx.send(message).is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }
    pub(crate) fn dispatch(&mut self, msg: Message) {
        let work = self.app.update(msg);
        self.schedule(work);
    }
    pub(crate) async fn until(&mut self, ready: impl Fn(&Hermes) -> bool) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !ready(&self.app) {
                let message = self.rx.recv().await.expect("window tasks disappeared");
                self.dispatch(message);
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Desktop timed out. Last banner: {:?}",
                self.app.banner.as_ref().map(|b| &b.text)
            )
        });
    }
    fn send(&mut self, text: &str) {
        self.app.composer = text_editor::Content::with_text(text);
        self.dispatch(Message::Send);
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[path = "../../engine/test_support/terminal_host.rs"]
mod fixture_host;

fn test_root() -> PathBuf {
    let path = PathBuf::from(
        std::env::var_os("HERMES_RUST_DATA_DIR").expect("provide an empty scratch profile"),
    );
    assert!(path.is_absolute() && path.is_dir() && path.read_dir().unwrap().next().is_none());
    path
}

#[test]
fn saved_credentials_precede_chat_bootstrap_and_remote_tabs_keep_their_targets() {
    const CHILD: &str = "HERMES_DESKTOP_ISOLATED_BOOTSTRAP_TEST";
    if std::env::var_os(CHILD).is_none() {
        let isolated = tempfile::tempdir().unwrap();
        let profile = isolated.path().join("profile");
        std::fs::create_dir(&profile).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "interaction_tests::saved_credentials_precede_chat_bootstrap_and_remote_tabs_keep_their_targets", "--test-threads=1", "--nocapture"])
            .env(CHILD, "1").env("HERMES_RUST_DATA_DIR", &profile)
            .env("HERMES_HOME", isolated.path().join("stock-home"))
            .env_remove("HERMES_RUST_BASE_URL").env_remove("HERMES_RUST_API_KEY").env_remove("HERMES_RUST_MODEL")
            .env_remove("OPENROUTER_API_KEY").env_remove("OPENAI_API_KEY").env_remove("ANTHROPIC_API_KEY")
            .output().unwrap();
        assert!(result.status.success(), "isolated bootstrap failed:\n{}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        return;
    }
    let root = test_root();
    assert!(std::env::var_os("HERMES_RUST_BASE_URL").is_none());
    assert!(std::env::var_os("HERMES_RUST_API_KEY").is_none());
    assert!(std::env::var_os("HERMES_RUST_MODEL").is_none());
    let config = Config { kind: Default::default(), cliproxyapi: None, base_url: hermes_engine::OPENAI.into(), model: "saved-model".into(), api_key: "synthetic-saved-key".into() };
    let vault = hermes_engine::credentials::EndpointStore::open(&root.join("providers")).unwrap();
    vault.save(None, "Saved provider", &config).unwrap();
    Preferences::save(&config, None).unwrap();
    let (mut app, boot) = Hermes::new();
    assert!(app.chat.has_startup_provider(&config), "the gateway captures the restored credential");
    drop(boot);
    let root = app.library.as_ref().unwrap().root().to_owned();
    app.connections.config.mode = connections::Mode::Remote;
    let origin = "http://127.0.0.1:1";
    app.connections.config.url = origin.into();
    connections::save_test_token(&root, origin, "test-token").unwrap();
    app.refresh_gateway_route();
    let view_key = remote::Route::remote(&root, origin, "").unwrap().view_key().unwrap();
    let a = remote::remote_summary(&root, &view_key, &json!({"id":"remote-a","title":"A"})).unwrap();
    let b = remote::remote_summary(&root, &view_key, &json!({"id":"remote-b","title":"B"})).unwrap();
    app.open_gateway_chat(a);
    app.open_gateway_chat(b);
    app.sessions.clear(); // A search/filter can omit either tab from the sidebar.
    let _ = app.tab_action(tabs::Action::Select("remote-a".into()));
    assert_eq!(app.current.as_ref().unwrap().id, "remote-a");
    let _ = app.tab_action(tabs::Action::Close("remote-a".into()));
    assert_eq!(app.current.as_ref().unwrap().id, "remote-b");
    let _ = app.tab_action(tabs::Action::Reopen);
    assert_eq!(app.current.as_ref().unwrap().id, "remote-a");
    let c = remote::remote_summary(&root, &view_key, &json!({"id":"remote-c","title":"C"})).unwrap();
    app.open_gateway_chat(c);
    let order = |app: &Hermes| app.tabs.entries.iter().map(|tab| tab.id.clone()).collect::<Vec<_>>();
    assert_eq!(order(&app), ["remote-b", "remote-a", "remote-c"]);
    // Dragging a tab over another moves it there; the drag ends with the button.
    let _ = app.tab_action(tabs::Action::Press("remote-c".into()));
    let _ = app.tab_action(tabs::Action::Hover(Some("remote-b".into())));
    let _ = app.tab_action(tabs::Action::Release);
    let _ = app.tab_action(tabs::Action::Hover(Some("remote-a".into())));
    assert_eq!(order(&app), ["remote-c", "remote-b", "remote-a"], "hovering after release does not move a tab");
    let _ = app.tab_action(tabs::Action::Menu("remote-c".into()));
    assert_eq!(app.tabs.menu.as_deref(), Some("remote-c"));
    let _ = app.tab_action(tabs::Action::CloseToRight("remote-b".into()));
    assert_eq!(order(&app), ["remote-c", "remote-b"]);
    assert!(app.tabs.menu.is_none());
    let _ = app.tab_action(tabs::Action::CloseOthers("remote-b".into()));
    assert_eq!(order(&app), ["remote-b"]);
    assert_eq!(app.current.as_ref().unwrap().id, "remote-b");
    let _ = app.tab_action(tabs::Action::Reopen);
    assert_eq!(app.current.as_ref().unwrap().id, "remote-c");
    let route = remote::Route::remote(&root, origin, "").unwrap();
    let directory = app.current.as_ref().unwrap().directory.clone();
    std::fs::create_dir_all(&directory).unwrap();
    app.chat.ready = true;
    let scope = app.archive_scope().unwrap();
    let results = json!({"hits":[{"rel":"General","text":"Previous search result"}]});
    let _ = app.update(Message::ArchiveResults(scope.clone(), Ok(results.clone())));
    assert!(app.archive_results.is_some());
    app.composer = text_editor::Content::with_text("Unsent draft owned by this login");
    let _ = app.gateway_policy(route.clone(), false);
    assert!(app.current.is_none());
    assert!(app.composer.text().is_empty());
    let _ = app.update(Message::ArchiveResults(scope, Ok(results)));
    assert!(app.archive_results.is_none());
    assert_eq!(std::fs::read_to_string(directory.join("draft.txt")).unwrap(), "Unsent draft owned by this login");
    let _ = app.gateway_policy(route, true);
    assert!(!directory.exists());
    app.connections.config.mode = connections::Mode::Local;
    app.refresh_gateway_route();
    assert!(app.tabs.entries.iter().all(|tab| !tab.id.starts_with("remote-")));
    assert!(app.sessions.iter().all(|session| !session.id.starts_with("remote-")));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_desktop_viewers_resume_the_same_tool_turn() {
    if !in_isolated_profile() {
        return;
    }
    use axum::{Json, Router, http::header, routing::post};
    let root = test_root();
    let _fixture_host = fixture_host::FixtureHost::for_profile(&root);
    let workspace = root.join("fixture-project");
    std::fs::create_dir_all(&workspace).unwrap();
    let library = Library::open(&root).unwrap();
    let project = library.add_project(&workspace).unwrap();
    library.select_project(Some(&project.id)).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let provider = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions",post(|Json(body):Json<Value>| async move {
            let message = body["messages"].as_array().unwrap().last().unwrap();
            if message["content"] == "provider-error" {
                return ([(header::CONTENT_TYPE,"text/event-stream")], "data: {\"error\":{\"message\":\"fixture rejected\"}}\n\n".to_owned());
            }
            let (delta, finish) = if message["role"] == "tool" { (json!({"content":"Clock read."}), "stop") }
                else { (json!({"tool_calls":[{"index":0,"id":"clock","function":{"name":"get_current_time","arguments":"{}"}}]}), "tool_calls") };
            let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            ([(header::CONTENT_TYPE,"text/event-stream")], format!("data: {frame}\n\ndata: [DONE]\n\n"))
        }))).await.unwrap();
    });
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), json!("manual"));
    hermes_engine::settings::ProfileSettings::update(&root, &changes).unwrap();
    let config = Config {
        kind: Default::default(),
        cliproxyapi: None,
        base_url: format!("http://{addr}/v1"),
        model: "fixture-model".into(),
        api_key: String::new(),
    };
    let mut child = None;
    let mut remote_owner = None;
    if let Some(exe) = std::env::var_os("HERMES_TEST_DESKTOP_EXE") {
        use std::process::{Command, Stdio};
        Preferences::save(&config, None).unwrap();
        let mut command = Command::new(exe);
        command
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(&root)
            .env("HERMES_RUST_DATA_DIR", &root)
            .env("HERMES_RUST_BASE_URL", &config.base_url)
            .env("HERMES_RUST_MODEL", &config.model)
            .env("HERMES_RUST_API_KEY", "")
            .stdin(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        child = Some(FixtureProcess(
            command
                .spawn()
                .expect("launch installed desktop executable as gateway"),
        ));
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if hermes_gateway::owner::discover(&root)
                    .await
                    .unwrap()
                    .is_some()
                {
                    break;
                }
                assert!(
                    child.as_mut().unwrap().0.try_wait().unwrap().is_none(),
                    "headless owner exited during startup"
                );
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .expect("independent owner did not publish a control endpoint");
    } else {
        let gateway =
            hermes_gateway::Gateway::start(hermes_gateway::GatewayConfig::new(&root, config))
                .await
                .unwrap();
        std::fs::write(
            root.join("connection.json"),
            json!({"mode":"remote","url":gateway.http_url()}).to_string(),
        )
        .unwrap();
        std::fs::write(root.join("connection-token"), gateway.token()).unwrap();
        remote_owner = Some(gateway);
    }
    let mut a = Window::new();
    a.until(|app| app.chat.ready).await;
    if remote_owner.is_some() {
        assert!(a.app.chat.is_remote());
        // The remote gateway can submit even when the viewer's local Nous account is signed out.
        a.app.config = a.app.portal_config();
        a.app.portal_connected = false;
        a.app.free_tier.status = None;
    }
    #[cfg(windows)]
    let terminal = if std::env::var_os("HERMES_TEST_INCLUDE_TERMINAL").is_some() {
        assert!(
            child.is_some(),
            "joint test requires HERMES_TEST_DESKTOP_EXE"
        );
        Some(crate::terminal::acceptance::open(&mut a).await)
    } else {
        None
    };
    let sid = a.app.current.as_ref().unwrap().id.clone();
    let mut b = Window::new();
    // Make selection explicit independently of the user's reopen-last-chat display preference.
    let selected = a.app.current.clone().unwrap();
    b.app.open_chat(selected);
    let attach = Task::batch(std::mem::take(&mut b.app.chat.tasks));
    b.schedule(attach);
    b.until(|app| app.chat.ready && app.current.as_ref().is_some_and(|s| s.id == sid))
        .await;
    a.send("clock");
    assert!(a.app.starter.held.is_none(), "the active gateway must receive the message");
    a.until(|app| !app.approvals.is_empty()).await;
    a.dispatch(Message::Close);
    drop(a);
    b.until(|app| !app.approvals.is_empty()).await;
    let prompt = &b.app.approvals[0];
    b.dispatch(Message::Approve(
        prompt.call.id.clone(),
        prompt.generation,
        true,
    ));
    b.until(|app| {
        !app.running
            && app.history.turns.last().is_some_and(|t| {
                t.entries
                    .iter()
                    .any(|e| matches!(e, Entry::Assistant {text,..} if text == "Clock read."))
            })
    })
    .await;
    assert_eq!(b.app.history.turns.len(), 1);
    assert_eq!(
        b.app.history.turns[0]
            .entries
            .iter()
            .filter(|e| matches!(e, Entry::Tool { .. }))
            .count(),
        1
    );
    let expected = b.app.history.clone();
    let summary = b.app.current.clone().unwrap();
    b.dispatch(Message::Close);
    drop(b);
    let mut reopened = Window::new();
    reopened.app.open_chat(summary);
    let attach = Task::batch(std::mem::take(&mut reopened.app.chat.tasks));
    reopened.schedule(attach);
    reopened
        .until(|app| app.chat.ready && app.history == expected)
        .await;
    #[cfg(windows)]
    if let Some(terminal) = terminal {
        terminal.resume(&mut reopened).await;
    }
    reopened.send("provider-error");
    reopened
        .until(|app| {
            !app.running
                && app
                    .history
                    .turns
                    .last()
                    .is_some_and(|t| matches!(t.status, hermes_engine::Status::Failed(_)))
        })
        .await;
    reopened.send("clock");
    reopened
        .until(|app| app.running && !app.approvals.is_empty())
        .await;
    reopened.dispatch(Message::Stop);
    reopened
        .until(|app| {
            !app.running
                && app
                    .history
                    .turns
                    .last()
                    .is_some_and(|t| t.status == hermes_engine::Status::Interrupted)
        })
        .await;
    drop(reopened);
    if let Some(gateway) = remote_owner {
        gateway.shutdown().await.unwrap();
    }
    if child.is_some() {
        hermes_gateway::owner::discover(&root)
            .await
            .unwrap()
            .unwrap()
            .stop()
            .await
            .unwrap();
    }
    provider.abort();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Nous Portal OAuth, a running local owner, and a new temporary profile"]
async fn nous_qwen_send_approve_stream_and_reopen() {
    let _ = test_root();
    Preferences::save(&Config {
        kind: Default::default(),
        cliproxyapi: None,
        base_url: portal::INFERENCE.into(),
        model: "qwen/qwen4-max:free".into(),
        api_key: String::new(),
    }, None)
    .unwrap();
    let mut a = Window::new();
    a.until(|app| app.chat.ready).await;
    a.send("Call get_current_time exactly once with an empty arguments object. Then report its exact UTC timestamp.");
    let mut granted = HashSet::new();
    loop {
        a.until(|app| {
            app.approvals.iter().any(|p| !granted.contains(&p.call.id))
                || (!app.running
                    && app
                        .history
                        .turns
                        .last()
                        .is_some_and(|t| t.status != hermes_engine::Status::Running))
        })
        .await;
        let Some(card) = a
            .app
            .approvals
            .iter()
            .find(|p| !granted.contains(&p.call.id))
        else {
            break;
        };
        assert_eq!(card.call.name, "get_current_time");
        granted.insert(card.call.id.clone());
        a.dispatch(Message::Approve(
            card.call.id.clone(),
            card.generation,
            true,
        ));
    }
    assert_eq!(granted.len(), 1);
    let expected = a.app.history.clone();
    assert_eq!(
        expected.turns.last().unwrap().status,
        hermes_engine::Status::Complete
    );
    let summary = a.app.current.clone().unwrap();
    a.dispatch(Message::Close);
    drop(a);
    let mut reopened = Window::new();
    reopened.app.open_chat(summary);
    let attach = Task::batch(std::mem::take(&mut reopened.app.chat.tasks));
    reopened.schedule(attach);
    reopened
        .until(|app| app.chat.ready && app.history == expected)
        .await;
}

/// Desktop startup selects its profile from the process environment.
/// Reruns the calling test alone in a child process with a new empty profile, because the desktop
/// profile is process-wide. Returns `true` in the child, where the test body runs, and `false` in the
/// parent once the child passed. The test is found by its thread name, so call it on the test thread.
pub(crate) fn in_isolated_profile() -> bool {
    const CHILD: &str = "MERCURY_ISOLATED_UI_TEST";
    let current = std::thread::current();
    let name = current.name().unwrap();
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return true;
    }
    let scratch = tempfile::tempdir().unwrap();
    let profile = scratch.path().join("native");
    std::fs::create_dir(&profile).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--include-ignored", "--nocapture"])
        .env(CHILD, name)
        .env("HERMES_RUST_DATA_DIR", &profile)
        .env("HERMES_HOME", scratch.path().join("stock"))
        .env("TZ", "America/New_York")
        .env_remove("HERMES_RUST_BASE_URL").env_remove("HERMES_RUST_API_KEY").env_remove("HERMES_RUST_MODEL")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    // A filter that matches nothing also exits 0, so require the one test to have run.
    assert!(
        result.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{name} failed in its isolated profile:\n{stdout}\n{}",
        String::from_utf8_lossy(&result.stderr),
    );
    false
}

pub(super) fn isolated_ui_test(run: impl FnOnce()) {
    if in_isolated_profile() {
        run();
    }
}

#[test]
fn a_first_launch_reserves_the_free_tier_and_its_sign_in_leads_to_the_nous_account() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        let status = app.free_tier.status.clone().unwrap();
        assert!(status.enabled && !status.available && !status.has_guest, "a new install may claim the trial");
        assert!(!app.free_tier.sign_in_open(), "nothing to sign out of before a claim");
        // A later launch of the same install still knows it was new.
        let (again, _boot) = Hermes::new();
        assert!(again.free_tier.status.unwrap().enabled);
        app.free_tier.status = Some(hermes_engine::free_tier::Status { has_guest: true, available: true, ..status });
        assert!(app.free_tier.sign_in_open());
        let _ = app.update(Message::FreeTier(free_tier::Action::SignIn));
        assert_eq!((app.screen, app.settings_view), (Screen::Provider, settings::View::Accounts));
    });
}

#[test]
fn library_image_cards_are_laid_out_on_the_page() {
    use iced_core::{Rectangle, renderer::Headless, widget::{Id, Operation}};
    struct Texts(Vec<(String, Rectangle)>);
    impl Operation for Texts {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) { operate(self) }
        fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) { self.0.push((text.to_owned(), bounds)); }
    }
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        screens::seed_library(&app);
        app.artifacts.load_now(app.library.as_ref().unwrap());
        let _ = app.update(Message::Navigate(Screen::Artifacts));
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Artifacts(artifacts::Message::Portal(artifacts::PortalMsg::Tab(artifacts::Filter::Images))));
        app.artifacts.portal_settle();
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None)).unwrap();
        let size = iced::Size::new(1220.0, 800.0);
        let mut ui = iced_runtime::UserInterface::build(app.view(), size, iced_runtime::user_interface::Cache::new(), &mut renderer);
        let mut texts = Texts(Vec::new());
        ui.operate(&renderer, &mut texts);
        // Each card's "chat · date" line, under its thumbnail.
        let cards: Vec<_> = texts.0.iter().filter(|(text, _)| text.starts_with("Kyoto trip files · ")).map(|(_, bounds)| *bounds).collect();
        assert_eq!(cards.len(), 4, "one card per seeded image");
        for bounds in cards {
            assert!(bounds.height > 0.0 && bounds.width > 0.0 && bounds.y > 0.0 && bounds.y + bounds.height < size.height, "card label off the page: {bounds:?}");
        }
    });
}

#[test]
fn releasing_a_pinned_drag_off_any_row_keeps_the_order_and_ends_the_drag() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        let library = app.library.as_ref().unwrap();
        let ids: Vec<String> = ["A", "B", "C"].iter().map(|title| {
            let session = library.create_session(None, Some(title)).unwrap();
            library.set_pinned(&session.id, true).unwrap();
            session.id
        }).collect();
        let order = |app: &Hermes| app.library.as_ref().unwrap()
            .list_sessions(&SessionQuery { pinned: Some(true), ..Default::default() }).unwrap()
            .into_iter().map(|s| s.id).collect::<Vec<_>>();
        let before = order(&app);
        let own_slot = PinSlot::Before(ids[1].clone());
        for action in [PinDrag::Leave(PinSlot::End), PinDrag::Over(own_slot.clone())] {
            let _ = app.update(Message::PinDrag(PinDrag::Start(ids[1].clone())));
            let _ = app.update(Message::PinDrag(PinDrag::Over(PinSlot::End)));
            let _ = app.update(Message::PinDrag(PinDrag::Leave(own_slot.clone())));
            assert_eq!(app.pin_drag.as_ref().unwrap().target, Some(PinSlot::End));
            let _ = app.update(Message::PinDrag(action));
            assert!(app.pin_drag.is_some());
            let _ = app.update(Message::PinDrag(PinDrag::Drop));
            assert!(app.pin_drag.is_none());
            assert!(app.banner.is_none());
            assert_eq!(order(&app), before);
        }
        let _ = app.update(Message::PinDrag(PinDrag::Start(ids[1].clone())));
        let _ = app.update(Message::PinDrag(PinDrag::Over(PinSlot::End)));
        let old_epoch = app.run_id;
        app.run_id += 1;
        let _ = app.update(Message::PinDrag(PinDrag::Drop));
        let _ = app.update(Message::PinMoved(old_epoch, Err("previous gateway replied".into())));
        assert_eq!(order(&app), before);
        // A stray release with no drag in flight is ignored.
        let _ = app.update(Message::PinDrag(PinDrag::Drop));
        assert!(app.pin_drag.is_none() && app.banner.is_none());
    });
}

#[test]
fn selecting_a_sidebar_chat_keeps_an_in_flight_attachment_with_its_owner() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        let library = app.library.as_ref().unwrap();
        let a = library.create_session(None, Some("A")).unwrap();
        let b = library.create_session(None, Some("B")).unwrap();
        app.current = Some(a.clone());
        app.sessions = vec![a.clone(), b.clone()];
        app.draft_files.pending = 1;
        let _task = app.update(Message::SelectChat(b.id));
        assert_eq!(app.current.as_ref().unwrap().id, a.id);
        assert_eq!(app.draft_files.pending, 1);
    });
}

/// Every text the window draws at 1220×800.
fn texts(app: &Hermes) -> Vec<String> {
    use iced_core::{Rectangle, renderer::Headless, widget::{Id, Operation}};
    struct Texts(Vec<String>);
    impl Operation for Texts {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) { operate(self) }
        fn text(&mut self, _id: Option<&Id>, _bounds: Rectangle, text: &str) { self.0.push(text.to_owned()); }
    }
    let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None)).unwrap();
    let mut ui = iced_runtime::UserInterface::build(app.view(), iced::Size::new(1220.0, 800.0), iced_runtime::user_interface::Cache::new(), &mut renderer);
    let mut found = Texts(Vec::new());
    ui.operate(&renderer, &mut found);
    found.0
}

#[test]
fn portal_tabs_show_the_context_menu_for_the_current_target() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        app.tabs.entries = ["First", "Second", "Third"].into_iter().map(|name| {
            tabs::Tab { id: name.into(), title: name.into(), draft: false }
        }).collect();
        let _ = app.update(Message::Tab(tabs::Action::Menu("Second".into())));
        let _ = app.update(Message::Tab(tabs::Action::PortalMenuMeasured("First".into(), Some(0.0))));
        assert!(app.tabs.portal_menu_offset.is_none());
        let _ = app.update(Message::Tab(tabs::Action::PortalMenuMeasured("Second".into(), Some(96.0))));
        let visible = texts(&app);
        assert!(visible.iter().any(|label| label == "Close others"));
        assert!(visible.iter().any(|label| label == "Close to the right"));
        let _ = app.update(Message::Tab(tabs::Action::Dismiss));
        assert!(!texts(&app).iter().any(|label| label == "Close others"));
    });
}

#[test]
fn an_agents_settings_tab_trades_the_agent_list_for_its_menu_and_draws_each_section_in_place() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        let _ = app.update(Message::Profile(profiles::Action::Select(profiles::current_name())));
        assert!(!texts(&app).iter().any(|t| t == "Back to agents"), "the overview keeps the agent list");
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::General))));
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "Back to agents") && shown.iter().any(|t| t == "RUNTIME") && shown.iter().any(|t| t == "Limits"), "{shown:?}");
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Instructions))));
        assert!(texts(&app).iter().any(|t| t == "SOUL.md"));
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Safety))));
        assert!(texts(&app).iter().any(|t| t == "Timeouts, allowlists and recovery"));
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Skills))));
        let _ = app.update(Message::Profile(profiles::Action::Elsewhere(profiles::Section::Skills)));
        assert_eq!(app.screen, Screen::Tools, "a section with its own page opens it");
        let _ = app.update(Message::Navigate(Screen::Profiles));
        let _ = app.update(Message::Profile(profiles::Action::Settings(None)));
        assert!(!texts(&app).iter().any(|t| t == "Back to agents"), "Back to agents returns the list");
    });
}

#[test]
fn instructions_keep_unsaved_soul_text_when_profiles_are_busy_and_show_retry_success() {
    use iced::widget::text_editor;
    use profiles::{Action, Section};

    isolated_ui_test(|| {
        const ORIGINAL: &str = "Choose the scenic route.";
        const UPDATED: &str = "Prefer short answers.";
        const SAVED: &str = "SOUL.md saved. It applies from the next message.";
        const BUSY: &str = "Profiles are busy; try saving SOUL.md again";
        const DIRTY: &str = "Unsaved changes";

        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        let profile = |app: &mut Hermes, action: Action| {
            let _ = app.update(Message::Profile(action));
        };
        for action in [Action::New, Action::NewName("work".into()), Action::Create, Action::Settings(Some(Section::Instructions))] {
            profile(&mut app, action);
        }
        let registry = app.library.as_ref().unwrap().registry().unwrap();
        let soul = registry.profile_path("work").unwrap().join("SOUL.md");
        let enter = |app: &mut Hermes, value: &str| {
            profile(app, Action::Soul(text_editor::Action::SelectAll));
            profile(app, Action::Soul(text_editor::Action::Edit(text_editor::Edit::Paste(std::sync::Arc::new(value.to_owned())))));
        };

        enter(&mut app, ORIGINAL);
        profile(&mut app, Action::SaveSoul);
        assert_eq!(std::fs::read_to_string(&soul).unwrap(), ORIGINAL);
        assert!(texts(&app).iter().any(|t| t == SAVED));
        enter(&mut app, UPDATED);

        let lock = std::fs::OpenOptions::new().read(true).write(true).open(registry.root().join("profiles.lock")).unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).unwrap();
        std::thread::scope(|scope| {
            let (release, wait) = std::sync::mpsc::channel::<()>();
            scope.spawn(move || {
                // Bound the lock hold so a regression to a blocking save fails instead of hanging.
                let _ = wait.recv_timeout(Duration::from_secs(5));
                drop(lock);
            });
            profile(&mut app, Action::SaveSoul);
            drop(release);
        });
        let failed = texts(&app);
        assert_eq!(failed.iter().filter(|t| *t == BUSY).count(), 1, "{failed:?}");
        assert!(failed.iter().any(|t| t == DIRTY) && !failed.iter().any(|t| t == SAVED), "{failed:?}");
        assert_eq!(std::fs::read_to_string(&soul).unwrap(), ORIGINAL);

        profile(&mut app, Action::SaveSoul);
        let succeeded = texts(&app);
        assert_eq!(succeeded.iter().filter(|t| *t == SAVED).count(), 1, "{succeeded:?}");
        assert!(!succeeded.iter().any(|t| t == BUSY || t == DIRTY), "{succeeded:?}");
        assert_eq!(std::fs::read_to_string(&soul).unwrap(), UPDATED);
    });
}

#[test]
fn a_newcomers_starter_ideas_leave_after_two_finished_chats_or_a_hide_and_show_ideas_brings_them_back() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        assert_eq!(starter::moment(&app), Some(starter::Moment::First));
        assert_eq!(starter::ideas(&app), Some(starter::Ideas::Shown));
        assert!(texts(&app).iter().any(|t| t == "Welcome to Hermes") && texts(&app).iter().any(|t| t == "Send me a morning briefing"));
        starter::note_finished(&mut app, "a");
        starter::note_finished(&mut app, "a");
        assert_eq!((starter::moment(&app), starter::ideas(&app)), (Some(starter::Moment::Back), Some(starter::Ideas::Shown)), "the same chat counts once");
        starter::note_finished(&mut app, "b");
        assert_eq!(starter::ideas(&app), Some(starter::Ideas::Retired));
        assert!(starter::check_in_due(&app) && texts(&app).iter().any(|t| t == "How’s Hermes going so far?"), "two finished chats bring the check-in");
        let _ = app.update(Message::Starter(starter::Action::CheckInDismiss));
        assert!(!starter::check_in_due(&app) && starter::check_in_reopenable(&app), "a dismissed check-in waits in the tray");
        let _ = app.update(Message::Tray(tray::Action::Run(tray::Item::CheckIn)));
        assert!(starter::check_in_due(&app));
        let _ = app.update(Message::Starter(starter::Action::CheckInAnswer));
        app.starter = starter::State::load();
        assert!(!starter::check_in_due(&app) && !starter::check_in_reopenable(&app), "an answer retires it for good");
        let _ = app.update(Message::Starter(starter::Action::Show));
        app.starter = starter::State::load();
        assert_eq!(starter::ideas(&app), Some(starter::Ideas::Shown), "Show ideas is kept");
        let _ = app.update(Message::Starter(starter::Action::Hide));
        assert_eq!(starter::ideas(&app), Some(starter::Ideas::Retired));
        assert!(texts(&app).iter().any(|t| t == "Show ideas"));
    });
}

#[test]
fn someone_with_chats_from_before_meets_the_rename_splash_and_is_not_a_newcomer() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let root = app.library.as_ref().unwrap().root().to_owned();
        app.onboarding = onboarding::State::load(&root, true);
        assert!(app.onboarding.open && texts(&app).iter().any(|t| t == "Hermes got a new look"));
        let _ = app.update(Message::Onboarding(onboarding::Action::Go(Screen::Cron)));
        assert!(!app.onboarding.open && app.screen == Screen::Cron, "a row goes to its new home");
        app.onboarding = onboarding::State::load(&root, false);
        assert!(!app.onboarding.open && app.onboarding.kind == onboarding::Kind::Rename, "the rename is remembered");
        assert!(!onboarding::newcomer(&app) && starter::ideas(&app).is_none(), "no starter ideas for someone from before");
    });
}

#[test]
fn another_agents_settings_are_edited_in_place_and_saved_to_its_own_folder() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        let _ = app.update(Message::Profile(profiles::Action::New));
        let _ = app.update(Message::Profile(profiles::Action::NewName("work".into())));
        let _ = app.update(Message::Profile(profiles::Action::Create));
        let own = app.library.as_ref().unwrap().root().to_owned();
        let before = hermes_engine::settings::ProfileSettings::load(&own).unwrap().redact_secrets;
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Safety))));
        assert!(profiles::owner_active(&app) && !texts(&app).iter().any(|t| t.contains("changed in its own window")), "{:?}", texts(&app));
        let _ = app.update(Message::ProfileSetting(profile_settings::Action::Set("redact_secrets", (!before).to_string(), settings::View::Safety)));
        let work = app.library.as_ref().unwrap().registry().unwrap().root().join("profiles/work");
        assert_eq!(hermes_engine::settings::ProfileSettings::load(&work).unwrap().redact_secrets, !before, "saved to work's folder");
        assert_eq!(hermes_engine::settings::ProfileSettings::load(&own).unwrap().redact_secrets, before, "this window's agent is untouched");
        assert_eq!(app.library.as_ref().unwrap().root(), own, "the window keeps its own library");
    });
}

#[test]
fn a_message_typed_before_portal_sign_in_is_held_not_lost_and_sign_up_starts_the_sign_in() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        app.config = app.portal_config();
        app.portal_connected = false;
        app.free_tier.status = None;
        assert!(starter::sign_up_required(&app));
        app.composer.perform(iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(std::sync::Arc::new("Plan my week".into()))));
        let _ = app.update(Message::Send);
        assert_eq!(app.starter.held.as_deref(), Some("Plan my week"));
        assert!(app.composer.text().trim().is_empty());
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "I can do that") && shown.iter().any(|t| t == "Plan my week"), "{shown:?}");
        assert!(!shown.iter().any(|t| t == "Send me a morning briefing"), "the held message replaces the landing");
        let _ = app.update(Message::Starter(starter::Action::SignUp));
        assert!(app.return_to_composer, "after sign in the chat comes back and the message is sent");
    });
}

#[test]
fn usage_stats_are_asked_from_the_tray_shared_only_on_a_yes_and_switched_off_in_settings() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        assert!(!app.usage_stats.sharing() && app.usage_stats.unanswered(), "nothing is shared until asked");
        let _ = app.update(Message::Tray(tray::Action::Toggle));
        assert!(texts(&app).iter().any(|t| t == "Share usage stats?"));
        let _ = app.update(Message::Tray(tray::Action::Run(tray::Item::UsageStats)));
        assert!(app.usage_stats.dialog && texts(&app).iter().any(|t| t == "Help improve Hermes"));
        let _ = app.update(Message::UsageStats(usage_stats::Action::Close));
        assert!(!app.usage_stats.dialog && app.usage_stats.unanswered(), "Not now leaves it unanswered");
        let _ = app.update(Message::UsageStats(usage_stats::Action::Answer(usage_stats::Answer::Shared)));
        app.usage_stats = usage_stats::State::load();
        assert!(app.usage_stats.sharing() && !app.usage_stats.unanswered(), "the yes is kept");
        let _ = app.update(Message::UsageStats(usage_stats::Action::Toggle(false)));
        assert!(!app.usage_stats.sharing(), "Settings turns it off");
    });
}

#[test]
fn the_portal_library_counts_its_kinds_and_steps_through_an_open_image_by_keyboard() {
    fn press(app: &mut Hermes, named: keyboard::key::Named) {
        let key = keyboard::Key::Named(named);
        let _ = app.dispatch_keyboard(keyboard::Event::KeyPressed { key: key.clone(), modified_key: key, physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(), text: None, repeat: false }, iced::event::Status::Ignored);
    }
    let page = |app: &mut Hermes, message: artifacts::PortalMsg| { let _ = app.update(Message::Artifacts(artifacts::Message::Portal(message))); app.artifacts.portal_settle(); };
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        screens::seed_library(&app);
        app.artifacts.load_now(app.library.as_ref().unwrap());
        let _ = app.update(Message::Navigate(Screen::Artifacts));
        app.artifacts.portal_settle();
        let all = texts(&app);
        assert!(all.iter().any(|t| t.starts_with("// 11 ITEMS")), "the panel's summary: {all:?}");
        // All's strips: each kind's head with its count and View all, links named from their address.
        for wanted in ["Images", "Files", "Links", "View all", "kyoto.travel/en", "itinerary.md", "MD"] {
            assert!(all.iter().any(|t| t == wanted), "{wanted} missing: {all:?}");
        }
        page(&mut app, artifacts::PortalMsg::Tab(artifacts::Filter::Images));
        assert!(texts(&app).iter().any(|t| t == "1–4 of 4 images"));
        let first = app.artifacts.first_image().unwrap();
        page(&mut app, artifacts::PortalMsg::View(first));
        assert!(texts(&app).iter().any(|t| t == "1 of 4"), "the preview takes the stage");
        press(&mut app, keyboard::key::Named::ArrowRight);
        app.artifacts.portal_settle();
        assert!(texts(&app).iter().any(|t| t == "2 of 4"), "→ steps to the next image");
        page(&mut app, artifacts::PortalMsg::Enlarge);
        press(&mut app, keyboard::key::Named::Escape);
        assert!(texts(&app).iter().any(|t| t == "2 of 4"), "Escape closes the full-window view first");
        press(&mut app, keyboard::key::Named::Escape);
        assert_eq!(app.screen, Screen::Artifacts, "then the preview, staying on Library");
        assert!(texts(&app).iter().any(|t| t == "1–4 of 4 images"));
    });
}

#[test]
fn the_bell_lights_for_unseen_news_and_a_cleared_row_stays_cleared_until_it_has_news_again() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        assert!(tray::has_news(&app), "a seen introduction is news once");
        let _ = app.update(Message::Tray(tray::Action::Toggle));
        assert!(app.tray.open && !tray::has_news(&app), "opening the tray sees it");
        app.updates.update = Some(updates::Update::for_test("0.2.0-main.58"));
        assert!(tray::has_news(&app), "an update is new news");
        let _ = app.update(Message::Tray(tray::Action::Clear(tray::Item::AppUpdate)));
        assert!(!tray::has_news(&app), "a cleared row leaves the tray");
        // Kept across launches; a newer update is news again.
        app.tray = tray::State::load();
        assert!(!tray::has_news(&app));
        app.updates.update = Some(updates::Update::for_test("0.2.0-main.59"));
        assert!(tray::has_news(&app));
        let _ = app.update(Message::Tray(tray::Action::Run(tray::Item::Introduction)));
        assert!(!app.tray.open && app.onboarding.open, "Open brings the introduction back");
    });
}

#[test]
fn a_running_app_hears_once_about_each_merged_release_when_checking_automatically() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        let found = |version: &str| Message::Updates(updates::Action::Checked(false, Ok(Some(updates::Update::for_test(version)))));
        app.updates.at_startup = false;
        let _ = app.update(Message::Updates(updates::Action::Recheck));
        assert!(!app.updates.busy && app.updates.update.is_none(), "no look while checking automatically is off");

        app.updates.at_startup = true;
        let _ = app.update(found("0.2.0-main.70"));
        assert!(app.banner.as_ref().is_some_and(|b| b.text.contains("0.2.0-main.70")), "a merged release is announced");
        app.banner = None;
        let _ = app.update(found("0.2.0-main.70"));
        assert!(app.banner.is_none(), "the same release found again stays quiet");
        let _ = app.update(found("0.2.0-main.71"));
        assert!(app.banner.as_ref().is_some_and(|b| b.text.contains("0.2.0-main.71")), "the next merge is announced");
    });
}

#[test]
fn another_agents_model_voice_and_providers_are_edited_on_its_page_and_saved_to_its_folder_only() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        let _ = app.update(Message::Navigate(Screen::Profiles));
        for step in [profiles::Action::New, profiles::Action::NewName("work".into()), profiles::Action::Create] { let _ = app.update(Message::Profile(step)); }
        let own = app.library.as_ref().unwrap().root().to_owned();
        let work = app.library.as_ref().unwrap().registry().unwrap().root().join("profiles/work");
        let prefs = |action| Message::Profile(profiles::Action::Prefs(action));
        let read = |path: std::path::PathBuf| std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let own_model = read(own.join("desktop-preferences.json"));

        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Providers))));
        assert!(texts(&app).iter().any(|t| t == "No custom endpoints yet."), "{:?}", texts(&app));
        for step in [agent_prefs::Action::FormName("Local".into()), agent_prefs::Action::FormUrl("http://127.0.0.1:8080/v1".into()), agent_prefs::Action::FormModel("llama".into()), agent_prefs::Action::Add] {
            let _ = app.update(prefs(step));
        }
        let saved = hermes_engine::credentials::EndpointStore::open(&work.join("providers")).unwrap().list().unwrap();
        assert_eq!(saved.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Local"], "saved to work's providers");
        assert!(hermes_engine::credentials::EndpointStore::open(&own.join("providers")).unwrap().list().unwrap().iter().all(|e| e.name != "Local"), "not this window's");

        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Model))));
        assert!(texts(&app).iter().any(|t| t == "Nous Portal") && texts(&app).iter().any(|t| t == "Local"));
        let _ = app.update(prefs(agent_prefs::Action::Route(Some(saved[0].id.clone()))));
        let _ = app.update(prefs(agent_prefs::Action::ModelId("llama-3".into())));
        let _ = app.update(prefs(agent_prefs::Action::SaveModel));
        assert_eq!(read(work.join("desktop-preferences.json")), Some(json!({"base_url": "http://127.0.0.1:8080/v1", "model": "llama-3", "endpoint": saved[0].id})));
        assert_eq!(read(own.join("desktop-preferences.json")), own_model, "this window's model is untouched");

        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Voice))));
        let _ = app.update(prefs(agent_prefs::Action::AutoRead(true)));
        credential_files::update_json(&work.join("voice-settings.json"), |saved: &mut voice::Preferences| {
            saved.voice_id = "selected-in-agent-window".into();
        }).unwrap();
        let _ = app.update(prefs(agent_prefs::Action::Speed(1.5)));
        let voice = read(work.join("voice-settings.json")).unwrap();
        assert_eq!((voice["auto_read"].as_bool(), voice["speed"].as_f64()), (Some(true), Some(1.5)));
        assert_eq!(voice["voice_id"], "selected-in-agent-window");
        assert!(!app.voice.preferences.auto_read, "this window's voice is untouched");

        let endpoint_store = hermes_engine::credentials::EndpointStore::open(&work.join("providers")).unwrap();
        let proxy = endpoint_store.save(None, "Proxy", &Config {
            base_url: "http://127.0.0.1:8317/v1".into(),
            model: "initial-proxy-model".into(),
            kind: ProviderKind::CliProxyApi,
            cliproxyapi: None,
            api_key: "proxy-fixture-key".into(),
        }).unwrap();
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Model))));
        let _ = app.update(prefs(agent_prefs::Action::Route(Some(proxy.id.clone()))));
        let path = work.join("desktop-preferences.json");
        Preferences::update_at(&path, |saved| { saved.extra.insert("future_setting".into(), json!(true)); }).unwrap();
        let _ = app.update(prefs(agent_prefs::Action::ModelId("replacement-proxy-model".into())));
        let _ = app.update(prefs(agent_prefs::Action::SaveModel));
        let model = read(path).unwrap();
        assert_eq!(model["model"], "replacement-proxy-model");
        assert_eq!(model["kind"], "cliproxyapi");
        assert_eq!(model["endpoint"], proxy.id);
        assert_eq!(model["future_setting"], true);
        assert!(model.get("api_key").is_none());

        let _ = app.update(prefs(agent_prefs::Action::Route(Some(saved[0].id.clone()))));
        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Providers))));
        let _ = app.update(prefs(agent_prefs::Action::Remove(saved[0].id.clone())));
        let model = read(work.join("desktop-preferences.json")).unwrap();
        assert_eq!(model["base_url"], hermes_engine::portal::INFERENCE, "removing the endpoint it used returns it to Nous Portal");

        let _ = app.update(Message::Profile(profiles::Action::Settings(Some(profiles::Section::Browser))));
        assert!(profiles::owner_active(&app) && !texts(&app).iter().any(|t| t.contains("changed in its own window")));
        assert_eq!(app.library.as_ref().unwrap().root(), own, "the window keeps its own library");
    });
}

#[test]
fn the_composers_effort_pill_is_where_the_reasoning_menu_opens() {
    isolated_ui_test(|| {
        use iced_core::{Rectangle, renderer::Headless, widget::{Id, Operation}};
        struct Trigger(Option<Rectangle>);
        impl Operation for Trigger {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) { operate(self) }
            fn container(&mut self, id: Option<&Id>, bounds: Rectangle) { if id == Some(&Id::new(reasoning::TRIGGER)) { self.0 = Some(bounds); } }
        }
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        app.models.catalog = vec![hermes_engine::models::Model { id: app.config.model.clone(), name: "Reasoner".into(), context_length: None,
            max_output_tokens: None, supported_parameters: vec!["reasoning".into()], free: true, ..Default::default() }];
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(appearance::UI_FONT, 16.into(), None)).unwrap();
        let mut ui = iced_runtime::UserInterface::build(app.view(), iced::Size::new(1220.0, 800.0), iced_runtime::user_interface::Cache::new(), &mut renderer);
        let mut found = Trigger(None);
        ui.operate(&renderer, &mut found);
        drop(ui);
        assert!(found.0.is_some(), "the pill carries the menu's anchor");
        let _ = app.update(Message::Reasoning(reasoning::Action::Anchor(reasoning::key(&app), found.0)));
        let _ = app.update(Message::Reasoning(reasoning::Action::Pick("high")));
        assert_eq!(app.models.reasoning_label(app.config.kind), "High", "a pick from the opened menu sticks");
    });
}

#[test]
fn a_bots_screen_card_opens_the_live_pane_and_only_the_viewer_in_control_drives_it() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.artwork = Some(shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(onboarding::Action::Close));
        for step in [bots::Action::New, bots::Action::Name("Ada".into()), bots::Action::Save] { let _ = app.update(Message::Bot(step)); }
        let _ = app.update(Message::Navigate(Screen::Profiles));
        let _ = app.update(Message::Profile(profiles::Action::Select("ada".into())));
        let (name, home) = bot_screen::target(&app).expect("a bot's page shows its screen");
        assert_eq!(name, "ada");
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "Screen"), "{shown:?}");
        if !hermes_engine::bot_desktop::supported_host() {
            assert!(shown.iter().any(|t| t == "Not available on this host"), "{shown:?}");
        }

        // As a Linux host with the screen running reports it.
        let running = hermes_engine::bot_desktop::Status { profile: name.clone(), supported: true, installed: true, running: true, ..Default::default() };
        app.bot_screen.seen(home.clone(), running, hermes_engine::bot_desktop::lease::Lease::default());
        assert!(texts(&app).iter().any(|t| t == "Live · agent in control") && texts(&app).iter().any(|t| t == "Open live"));
        let _ = app.update(Message::BotScreen(bot_screen::Action::OpenLive(name.clone(), home.clone())));
        assert!(app.bot_screen.live_open());
        let (input, sent) = std::sync::mpsc::channel();
        let _ = app.update(Message::BotScreen(bot_screen::Action::Stream(0, bot_screen::Event::Attached(bot_screen::Input(input)))));
        assert!(texts(&app).iter().any(|t| t == "Take over"));

        let _ = app.update(Message::BotScreen(bot_screen::Action::Pointer(10, 20)));
        let _ = app.update(Message::BotScreen(bot_screen::Action::Key(true, 0x61)));
        assert!(sent.try_recv().is_err(), "nothing reaches the screen while the agent is in control");

        let viewer = app.bot_screen.viewer().to_owned();
        let held = hermes_engine::bot_desktop::lease::acquire(&home, &viewer, "take over").unwrap();
        let epoch = held.epoch;
        let _ = app.update(Message::BotScreen(bot_screen::Action::Leased(home.clone(), viewer.clone(), Ok(held.clone()))));
        let shown = texts(&app);
        assert!(shown.iter().any(|t| t == "You are in control") && shown.iter().any(|t| t == "Hand back"), "{shown:?}");
        let _ = app.update(Message::BotScreen(bot_screen::Action::Pointer(10, 20)));
        assert_eq!(sent.try_recv().unwrap(), bot_screen::ScreenWrite::Input { epoch, bytes: vec![5, 0, 0, 10, 0, 20] });
        let _ = app.update(Message::BotScreen(bot_screen::Action::Key(true, 0x61)));
        assert_eq!(sent.try_recv().unwrap(), bot_screen::ScreenWrite::Input { epoch, bytes: vec![4, 1, 0, 0, 0, 0, 0, 0x61] });

        let other = hermes_engine::bot_desktop::lease::release(&home, "", true).and_then(|_| hermes_engine::bot_desktop::lease::acquire(&home, "someone-else", "")).unwrap();
        let _ = app.update(Message::BotScreen(bot_screen::Action::Leased(home.clone(), viewer.clone(), Ok(other))));
        assert!(texts(&app).iter().any(|t| t == "Hand back (force)"));
        let _ = app.update(Message::BotScreen(bot_screen::Action::Pointer(1, 1)));
        assert!(sent.try_recv().is_err(), "another viewer's control is not ours");
        let _ = app.update(Message::BotScreen(bot_screen::Action::Leased(home.clone(), viewer.clone(), Ok(held.clone()))));
        let _ = app.update(Message::BotScreen(bot_screen::Action::Key(true, 0xff0d)));
        assert!(sent.try_recv().is_err(), "a stale lease reply cannot restore input");
        let _ = app.update(Message::BotScreen(bot_screen::Action::CloseLive));
        assert!(!app.bot_screen.live_open());
        let _ = app.update(Message::BotScreen(bot_screen::Action::OpenLive(name, home.clone())));
        assert_ne!(app.bot_screen.viewer(), viewer);
        let _ = app.update(Message::BotScreen(bot_screen::Action::Leased(home, viewer, Ok(held))));
        assert!(app.bot_screen.live_open());
    });
}

#[test]
fn keys_reach_the_screen_as_x_keysyms() {
    use iced::keyboard::{Key, key::Named};
    assert_eq!(bot_screen::keysym(&Key::Named(Named::Enter)), Some(0xff0d));
    assert_eq!(bot_screen::keysym(&Key::Character("a".into())), Some(0x61));
    assert_eq!(bot_screen::keysym(&Key::Character("é".into())), Some(0xe9));
    assert_eq!(bot_screen::keysym(&Key::Character("€".into())), Some(0x0100_20ac));
}

/// A delayed action from the previous chat leaves the current message menu alone.
#[tokio::test]
async fn message_context_menu_toggles_and_ignores_stale_actions() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let _root = test_root();
    let mut window = Window::new();
    window.until(|app| app.library.is_some()).await;
    let epoch = window.app.run_id;
    window.dispatch(Message::MessageMenu(epoch, 0, usize::MAX));
    assert_eq!(window.app.message_menu, Some((epoch, 0, usize::MAX)));
    window.dispatch(Message::MessageMenu(epoch, 0, usize::MAX));
    assert_eq!(window.app.message_menu, None);
    window.dispatch(Message::MessageMenu(epoch, 0, 0));
    window.dispatch(Message::Resend(epoch.wrapping_sub(1), 0));
    assert_eq!(window.app.message_menu, Some((epoch, 0, 0)));
    window.dispatch(Message::Resend(epoch, 0));
    assert_eq!(window.app.message_menu, None);
}

/// The composer context menu toggles, Select all selects the buffer, and Cut
/// removes the selection (the text side; the clipboard write is fire-and-forget).
#[tokio::test]
async fn composer_context_menu_actions() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let root = test_root();
    let mut window = Window::new();
    window.until(|app| app.library.is_some()).await;

    window.app.composer = text_editor::Content::with_text("hello world");
    assert!(!window.app.composer_menu, "menu starts closed");
    window.dispatch(Message::ComposerMenu);
    assert!(window.app.composer_menu, "right-click opens the menu");
    window.dispatch(Message::ComposerMenu);
    assert!(!window.app.composer_menu, "second right-click closes it");

    window.dispatch(Message::ComposerSelectAll);
    assert!(!window.app.composer_menu, "action closes the menu");
    assert_eq!(window.app.composer.selection().as_deref(), Some("hello world"), "select all covers the buffer");

    window.dispatch(Message::ComposerCut);
    assert!(window.app.composer.text().is_empty(), "cut removes the selection");

    let epoch = window.app.run_id;
    window.dispatch(Message::PasteIntoComposer(epoch.wrapping_sub(1), Some("old chat".into())));
    assert!(window.app.composer.text().is_empty(), "a stale clipboard result leaves the new chat alone");
    window.dispatch(Message::PasteIntoComposer(epoch, Some("current chat".into())));
    assert_eq!(window.app.composer.text().trim_end(), "current chat");

    let _ = root;
}
