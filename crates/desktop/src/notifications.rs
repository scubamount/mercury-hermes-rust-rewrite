//! Device-local desktop alerts. Only event types emitted by the native runtime
//! are offered in the preferences. Provider prompts and chat text stay private.
use super::{Hermes, Message, remote, ui};
use iced::{Element, Task, widget::{button, column, container, text}};
use serde::{Deserialize,Serialize};
use std::{io::Write,path::Path};

#[derive(Clone, Copy, Debug)]
pub(super) enum Kind { All, Approval, Ready, Failed, Mute }
#[derive(Clone,Debug)]
pub(super) enum Action { Focus(bool), Set(Kind,bool), Test, Receipt(Result<(),String>,bool) }
#[derive(Clone,Serialize,Deserialize)]
#[serde(default)]
struct Prefs {enabled:bool,approval:bool,ready:bool,failed:bool,mute:bool}
impl Default for Prefs {fn default()->Self{Self{enabled:true,approval:true,ready:true,failed:true,mute:false}}}
impl Prefs {
    fn field(&mut self,kind:Kind)->&mut bool {
        match kind{Kind::All=>&mut self.enabled,Kind::Approval=>&mut self.approval,Kind::Ready=>&mut self.ready,Kind::Failed=>&mut self.failed,Kind::Mute=>&mut self.mute}
    }
}
pub(super) struct State {prefs:Prefs, focused:bool, feedback:Option<Result<String,String>>}
impl Default for State{fn default()->Self{Self{prefs:Prefs::default(),focused:true,feedback:None}}}
impl State{
    pub fn load(root:&Path)->Self{
        let mut state=Self::default();
        match std::fs::File::open(root.join("desktop-notifications.json")){
            Ok(file)=>match serde_json::from_reader(file){Ok(p)=>state.prefs=p,Err(e)=>state.feedback=Some(Err(e.to_string()))},
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
            Err(e)=>state.feedback=Some(Err(e.to_string())),
        } state
    }
}
pub(super) fn focus(event:iced::Event,_:iced::event::Status,_:iced::window::Id)->Option<Message>{
    match event{
        iced::Event::Window(iced::window::Event::Focused)=>Some(Message::Notification(Action::Focus(true))),
        iced::Event::Window(iced::window::Event::Unfocused)=>Some(Message::Notification(Action::Focus(false))),
        _=>None,
    }
}
pub(super) fn on_event(app:&Hermes,event:&Message)->Task<Message>{
    match alert_for(app,event) { Some(body)=>send(body,app.notifications.prefs.mute,false), None=>Task::none() }
}
/// What this message should announce, if anything. Notifications run before the chat update, so the
/// chat's own rules are applied here: the window is in the background, the frame belongs to this
/// connection, and a terminal frame has to be about the turn the chat is on.
pub(super) fn alert_for(app:&Hermes,event:&Message)->Option<&'static str>{
    let state=&app.notifications;
    if state.focused || !state.prefs.enabled {return None;}
    let Message::Gateway(epoch,update)=event else {return None};
    if *epoch!=app.run_id {return None;}
    let known:Vec<&str>=app.approvals.iter().map(|approval|approval.call.id.as_str()).collect();
    alert(&state.prefs,&known,app.chat.generation,update)
}
/// The alert a gateway update for the open chat calls for. Approvals arrive in snapshots; `known`
/// are the ones already shown. `current_generation` is the turn the chat is on.
fn alert(prefs:&Prefs,known:&[&str],current_generation:u64,update:&remote::Update)->Option<&'static str>{
    match update {
        remote::Update::Snapshot(snapshot) if prefs.approval => {
            let prompts=snapshot["prompts"].as_array().map(|prompts|prompts.iter().collect::<Vec<_>>())
                .unwrap_or_else(||snapshot.get("pending_approval").into_iter().collect());
            prompts.iter().filter_map(|prompt|prompt["prompt_id"].as_str().or(prompt["request_id"].as_str()))
                .any(|id|!known.contains(&id)).then_some("Approval needed")
        }
        remote::Update::Event(frame) if frame["type"]=="message.complete" => {
            // A terminal frame from an earlier turn is stale: the chat view does not settle it
            // (chat_view::update), so it must not announce a turn that is not on screen. A newer
            // turn's frame is not stale; the chat records it for the snapshot that follows.
            if remote::frame_generation(frame,current_generation)<current_generation {return None;}
            match remote::terminal_status(&frame["payload"])? {
                hermes_engine::Status::Complete if prefs.ready=>Some("Response ready"),
                hermes_engine::Status::Failed(_) if prefs.failed=>Some("Turn failed"),
                _=>None,
            }
        }
        _=>None,
    }
}
fn send(body:&'static str,mute:bool,test:bool)->Task<Message>{
    Task::perform(deliver(body,mute),move|r|Message::Notification(Action::Receipt(r,test)))
}
pub(super) fn update(app:&mut Hermes,action:Action)->Task<Message>{
    let state=&mut app.notifications;
    match action{
        Action::Focus(on)=>state.focused=on,
        Action::Set(kind,on)=>{
            let Some(lib)=&app.library else{return Task::none()};
            let write=||->anyhow::Result<Prefs>{
                let path=lib.root().join("desktop-notifications.json");
                let lock=std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path.with_extension("lock"))?;
                fs2::FileExt::lock_exclusive(&lock)?;
                let mut prefs=match std::fs::File::open(&path) { Ok(f)=>serde_json::from_reader(f)?, Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Prefs::default(), Err(e)=>return Err(e.into()) };
                *prefs.field(kind)=on;
                let mut file=tempfile::NamedTempFile::new_in(lib.root())?;
                serde_json::to_writer_pretty(&mut file,&prefs)?; file.flush()?;file.as_file().sync_all()?;file.persist(path)?;
                Ok(prefs)
            };
            match write(){Ok(prefs)=>{state.prefs=prefs;state.feedback=None;},Err(e)=>state.feedback=Some(Err(e.to_string()))}
        }
        Action::Test=>return send("Notifications are working.",state.prefs.mute,true),
        Action::Receipt(Err(e),_)=>state.feedback=Some(Err(e)),
        Action::Receipt(Ok(()),true)=>state.feedback=Some(Ok("Test sent. Check Notification Centre if Focus is enabled.".into())),
        Action::Receipt(Ok(()),false)=>{}
    } Task::none()
}
pub(super) fn view(app:&Hermes)->Element<'_,Message>{
    let p=ui::palette(app.dark);
    let state=&app.notifications;
    let mut body=column![text("OS notifications. Per device.").size(13).color(p.muted)].spacing(16);
    let mut rows=Vec::new();
    for (kind,name,description,on) in [
        (Kind::All,"Enable notifications","Off silences every notification below.",state.prefs.enabled),
        (Kind::Approval,"Approval needed","A command is waiting for you to approve or reject it.",state.prefs.approval),
        (Kind::Ready,"Response ready","A turn finished while Hermes was in the background.",state.prefs.ready),
        (Kind::Failed,"Turn failed","Background turn errors.",state.prefs.failed),
        (Kind::Mute,"Mute notification sounds","Deliver OS notifications silently.",state.prefs.mute),
    ]{
        let enabled=state.prefs.enabled||matches!(kind,Kind::All|Kind::Mute);
        let control:Element<'_,Message>=if enabled {super::settings::switch(on,move|on|Message::Notification(Action::Set(kind,on)),app.dark)}
            else {container(text("Off").size(12).color(p.muted)).into()};
        rows.push(super::settings::card_row(name,description,control,app.dark));
    }
    body=body.push(super::settings::card(rows,app.dark));
    body=body.push(button(text("Send test notification").size(13)).on_press_maybe(state.prefs.enabled.then_some(Message::Notification(Action::Test))));
    if let Some(result)=&state.feedback{body=body.push(match result{Ok(s)=>text(s).color(p.muted),Err(s)=>text(s).color(iced::Color::from_rgb8(194,61,64))}.size(12));}
    super::settings::settings_content(body.into())
}
#[cfg(target_os="linux")]
async fn deliver(body:&str,mute:bool)->Result<(),String>{
    use std::collections::HashMap;
    use zbus::zvariant::Value;
    let connection=zbus::Connection::session().await.map_err(|e|e.to_string())?;
    let proxy=zbus::Proxy::new(&connection,"org.freedesktop.Notifications","/org/freedesktop/Notifications","org.freedesktop.Notifications").await.map_err(|e|e.to_string())?;
    let mut hints=HashMap::new();hints.insert("suppress-sound",Value::from(mute));
    hints.insert("desktop-entry",Value::from("com.nousresearch.hermes.rust-development"));
    let _:u32=proxy.call("Notify",&("Hermes",0u32,"com.nousresearch.hermes.rust-development","Hermes",body,Vec::<String>::new(),hints,-1i32)).await.map_err(|e|e.to_string())?;
    Ok(())
}
#[cfg(target_os="windows")]
async fn deliver(body:&str,mute:bool)->Result<(),String>{
    const APP_ID:&str="NousResearch.Hermes.RustDevelopment";
    let body=body.to_owned();
    tokio::task::spawn_blocking(move||{
        use std::{os::windows::ffi::OsStrExt,ffi::OsStr,ptr};
        use windows_sys::Win32::System::Registry::*;
        fn wide(s:&OsStr)->Vec<u16>{s.encode_wide().chain(Some(0)).collect()}
        let mut key=ptr::null_mut();
        let app=wide(OsStr::new(&format!("Software\\Classes\\AppUserModelId\\{APP_ID}")));
        unsafe{
            let status=RegCreateKeyExW(HKEY_CURRENT_USER,app.as_ptr(),0,ptr::null(),REG_OPTION_NON_VOLATILE,KEY_SET_VALUE,ptr::null(),&mut key,ptr::null_mut());
            if status!=0{return Err(std::io::Error::from_raw_os_error(status as i32).to_string())}
            let name=wide(OsStr::new("DisplayName"));let value=wide(OsStr::new("Hermes"));
            let status=RegSetValueExW(key,name.as_ptr(),0,REG_SZ,value.as_ptr().cast(),(value.len()*2) as u32);
            RegCloseKey(key);
            if status!=0{return Err(std::io::Error::from_raw_os_error(status as i32).to_string())}
        }
        // A WinRT toast through the current `windows` crate (winrt-notification's windows 0.24
        // import library bound enclave APIs to vertdll.dll, which fails to load in a normal process).
        use windows::{Data::Xml::Dom::XmlDocument, UI::Notifications::{ToastNotification, ToastNotificationManager}, core::HSTRING};
        let escape=|t:&str|t.replace('&',"&amp;").replace('<',"&lt;").replace('>',"&gt;").replace('"',"&quot;");
        let audio=if mute {"<audio silent=\"true\"/>"} else {""};
        let xml=format!("<toast><visual><binding template=\"ToastGeneric\"><text>Hermes</text><text>{}</text></binding></visual>{audio}</toast>",escape(&body));
        let show=||->windows::core::Result<()>{
            let document=XmlDocument::new()?;
            document.LoadXml(&HSTRING::from(xml.as_str()))?;
            let toast=ToastNotification::CreateToastNotification(&document)?;
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)
        };
        show().map_err(|e|e.to_string())
    }).await.map_err(|e|e.to_string())?
}
#[cfg(not(any(target_os="linux",target_os="windows",target_os="macos")))]
async fn deliver(_:&str,_:bool)->Result<(),String>{Err("Native alerts are unavailable on this operating system.".into())}
#[cfg(target_os="macos")]
async fn deliver(body:&str,mute:bool)->Result<(),String>{
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSBundle,NSError,NSString};
    use objc2_user_notifications::{UNAuthorizationOptions as Options,UNMutableNotificationContent,UNNotificationRequest,UNNotificationSound,UNUserNotificationCenter};
    // Objective-C objects and blocks are created and registered in synchronous
    // scopes. Only the owned Rust channels cross suspension points.
    let (send,auth)=async_channel::bounded(1);
    unsafe{
        if NSBundle::mainBundle().bundleIdentifier().is_none(){return Err("Open the packaged Hermes app to send macOS notifications.".into());}
        let callback=RcBlock::new(move|granted:Bool,error:*mut NSError|{
            let outcome=if let Some(err)=error.as_ref(){Err(err.localizedDescription().to_string())}else if granted.as_bool(){Ok(())}else{Err("Allow Hermes notifications in macOS System Settings.".into())};
            let _=send.try_send(outcome);
        });
        UNUserNotificationCenter::currentNotificationCenter().requestAuthorizationWithOptions_completionHandler(Options::Alert|Options::Sound,&callback);
    }
    auth.recv().await.map_err(|_|"Notification authorization was interrupted")??;
    let (send,delivered)=async_channel::bounded(1);
    unsafe{
        let content=UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str("Hermes"));content.setBody(&NSString::from_str(body));
        if !mute{content.setSound(Some(&UNNotificationSound::defaultSound()));}
        static NEXT:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(0);
        let id=NSString::from_str(&format!("hermes.{}.{}",std::process::id(),NEXT.fetch_add(1,std::sync::atomic::Ordering::Relaxed)));
        let request=UNNotificationRequest::requestWithIdentifier_content_trigger(&id,&content,None);
        let callback=RcBlock::new(move|error:*mut NSError|{let _=send.try_send(error.as_ref().map_or(Ok(()),|e|Err(e.localizedDescription().to_string())));});
        UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(&request,Some(&callback));
    }
    delivered.recv().await.map_err(|_|"macOS did not acknowledge the notification")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gateway_approvals_and_finished_turns_raise_alerts() {
        let prefs=Prefs::default();
        let current=7;
        let snapshot=|prompts:serde_json::Value|remote::Update::Snapshot(json!({"running":true,"prompts":prompts}));
        assert_eq!(alert(&prefs,&[],current,&snapshot(json!([{"prompt_id":"a"}]))),Some("Approval needed"));
        assert_eq!(alert(&prefs,&["a"],current,&snapshot(json!([{"prompt_id":"a"}]))),None,"an approval already shown is not announced again");
        assert_eq!(alert(&prefs,&["a"],current,&snapshot(json!([{"prompt_id":"a"},{"request_id":"b"}]))),Some("Approval needed"));
        assert_eq!(alert(&prefs,&[],current,&remote::Update::Snapshot(json!({"pending_approval":{"request_id":"c"}}))),Some("Approval needed"));
        assert_eq!(alert(&prefs,&[],current,&snapshot(json!([]))),None);
        let done=|status:&str|remote::Update::Event(json!({"type":"message.complete","payload":{"status":status,"error":"boom"}}));
        assert_eq!(alert(&prefs,&[],current,&done("complete")),Some("Response ready"));
        assert_eq!(alert(&prefs,&[],current,&done("failed")),Some("Turn failed"));
        assert_eq!(alert(&prefs,&[],current,&done("interrupted")),None);
        assert_eq!(alert(&prefs,&[],current,&remote::Update::Event(json!({"type":"message.delta","payload":{"text":"x"}}))),None);
        let subagent=|status:&str|remote::Update::Event(json!({"type":"subagent.progress","payload":{"id":"child","delegation_id":"delegate","goal":"Subtask","status":status,"task_index":0,"task_count":1}}));
        assert_eq!(alert(&prefs,&[],current,&subagent("completed")),None,"a subagent finishing is not this turn's completion");
        assert_eq!(alert(&prefs,&[],current,&subagent("failed")),None,"a subagent failure is not this turn's failure");
        let quiet=Prefs{approval:false,ready:false,failed:false,..Prefs::default()};
        assert_eq!(alert(&quiet,&[],current,&snapshot(json!([{"prompt_id":"a"}]))),None);
        assert_eq!(alert(&quiet,&[],current,&done("complete")),None);
        assert_eq!(alert(&quiet,&[],current,&done("failed")),None);
    }

    #[test]
    fn a_stale_turn_never_raises_a_completion_or_failure_alert() {
        let prefs=Prefs::default();
        let done=|generation:Option<u64>,status:&str|remote::Update::Event(match generation {
            Some(generation)=>json!({"type":"message.complete","execution_generation":generation,"payload":{"status":status,"error":"boom"}}),
            None=>json!({"type":"message.complete","payload":{"status":status,"error":"boom"}}),
        });
        assert_eq!(alert(&prefs,&[],12,&done(Some(11),"complete")),None,"an earlier turn's completion is stale");
        assert_eq!(alert(&prefs,&[],12,&done(Some(11),"failed")),None,"an earlier turn's failure is stale");
        assert_eq!(alert(&prefs,&[],12,&done(Some(12),"complete")),Some("Response ready"));
        assert_eq!(alert(&prefs,&[],12,&done(Some(12),"failed")),Some("Turn failed"));
        assert_eq!(alert(&prefs,&[],12,&done(Some(13),"complete")),Some("Response ready"),"a newer turn is not stale");
        assert_eq!(alert(&prefs,&[],12,&done(None,"complete")),Some("Response ready"),"a frame without a generation belongs to the current turn");
        let quiet=Prefs{ready:false,failed:false,..Prefs::default()};
        assert_eq!(alert(&quiet,&[],12,&done(Some(12),"complete")),None);
        assert_eq!(alert(&quiet,&[],12,&done(Some(12),"failed")),None);
    }

    /// The dispatch the desktop runs while it is in the background. Both frames arrive on the one
    /// connection; only the live turn may announce, and the preferences still decide.
    #[test]
    fn a_background_window_announces_only_this_connections_current_turn() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app,_boot)=crate::Hermes::new();
            app.run_id=4;
            app.chat.generation=12;
            app.notifications.focused=false;
            let done=|generation:u64,status:&str|Message::Gateway(4,remote::Update::Event(json!({
                "type":"message.complete","execution_generation":generation,
                "payload":{"status":status,"error":"boom"},
            })));
            assert_eq!(alert_for(&app,&done(11,"complete")),None,"an older frame in this connection announces nothing");
            assert_eq!(alert_for(&app,&done(11,"failed")),None,"an older frame's failure announces nothing either");
            assert_eq!(alert_for(&app,&done(12,"complete")),Some("Response ready"));
            app.notifications.prefs.ready=false;
            assert_eq!(alert_for(&app,&done(12,"complete")),None,"the preference still decides");
            app.notifications.prefs.ready=true;
            app.notifications.prefs.failed=false;
            assert_eq!(alert_for(&app,&done(12,"failed")),None,"the failure preference still decides");
            app.notifications.prefs.failed=true;
            app.notifications.focused=true;
            assert_eq!(alert_for(&app,&done(12,"complete")),None,"a focused window announces nothing");
            app.notifications.focused=false;
            let other=Message::Gateway(3,remote::Update::Event(json!({
                "type":"message.complete","execution_generation":12,"payload":{"status":"complete"},
            })));
            assert_eq!(alert_for(&app,&other),None,"another connection's frame is ignored");
            let approval=Message::Gateway(4,remote::Update::Snapshot(json!({"running":true,"prompts":[{"prompt_id":"a","execution_generation":12}]})));
            assert_eq!(alert_for(&app,&approval),Some("Approval needed"),"approvals still announce");
        });
    }
}
