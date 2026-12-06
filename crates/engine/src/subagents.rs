//! `delegate_task` (tools/delegate_tool.py): the agent spawns child agents in
//! isolated contexts, each with its own saved session under
//! `<profile>/subagents/`, running in parallel (at most 3 at once). Children
//! cannot delegate further. Their tool approvals reach the user like the
//! parent's, and every change streams as an `Event::Subagent` for the Agents
//! page's spawn tree. The parent gets each child's final answer.
use crate::{CancellationToken, Config, Entry, Event, Session, Status};
use async_channel::Sender;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{future::Future, io::Write, path::{Path, PathBuf}, pin::Pin, sync::{Arc, atomic::{AtomicU64, Ordering}}};

pub const MAX_TASKS: usize = 6;
pub const MAX_CONCURRENT: usize = 3;

/// A child's status is durable, so a client that reconnects after the turn or after a restart can
/// read what each child did instead of only the parent's saved tool result (issue #99, R-05).
/// Records live beside the child transcripts under `<profile>/subagents/`; a separate file name
/// keeps them apart from the session directories and from the `subagents/` listing itself.
fn outcome_path(profile_root: &Path, progress: &Progress) -> PathBuf {
    profile_root.join("subagents").join(format!("{}.outcome.json", progress.id))
}

fn save_outcome(profile_root: &Path, progress: &Progress) {
    let path = outcome_path(profile_root, progress);
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
        // Write a sibling and rename over the record: a reader never sees half a document, which
        // matters because the reader is what a restart trusts.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let temp = path.with_extension(format!("json.{}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::File::create(&temp)?.write_all(&serde_json::to_vec(progress)?)?;
        std::fs::rename(&temp, &path).inspect_err(|_| { let _ = std::fs::remove_file(&temp); })
    };
    // A status record is a courtesy to a reconnecting client; losing one must not fail a child.
    if let Err(e) = write() { eprintln!("could not save a delegation outcome: {e}"); }
}

/// Read back the durable outcomes for one profile. Any record still `queued` or `running` belongs
/// to work a restart cut short, so it reads as `interrupted`: an explicit recoverable state rather
/// than a child that silently vanished.
pub fn outcomes(profile_root: &Path) -> Vec<Progress> {
    let dir = profile_root.join("subagents");
    let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
    let mut outcomes: Vec<Progress> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".outcome.json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<Progress>(&bytes).ok())
        .collect();
    for outcome in &mut outcomes {
        if matches!(outcome.status.as_str(), "queued" | "running") { outcome.status = "interrupted".into(); }
    }
    outcomes.sort_by(|a, b| a.delegation_id.cmp(&b.delegation_id).then(a.task_index.cmp(&b.task_index)));
    outcomes
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Progress {
    pub id: String, pub delegation_id: String, pub goal: String,
    /// queued | running | completed | failed | interrupted
    pub status: String,
    pub task_index: usize, pub task_count: usize, pub started_at: i64, pub updated_at: i64,
    pub summary: Option<String>, pub current_tool: Option<String>, pub tool_count: usize,
    pub preview: String, pub session_dir: PathBuf, pub model: String,
}

pub fn spec() -> Value {
    json!({"type":"function","function":{"name":"delegate_task","description":format!("Spawn up to {MAX_TASKS} subagents in isolated contexts to work in parallel ({MAX_CONCURRENT} at a time). Each child sees only its own goal and context, can use the same tools (not delegation), and returns a final answer. Use for independent, self-contained pieces of work."),
        "parameters":{"type":"object","properties":{"tasks":{"type":"array","minItems":1,"maxItems":MAX_TASKS,"items":{"type":"object","properties":{
            "goal":{"type":"string","description":"What this subagent should accomplish. Be specific and self-contained."},
            "context":{"type":"string","description":"Background THIS child needs: file paths, error messages, constraints."}},"required":["goal"]}}},"required":["tasks"]}}})
}

fn now() -> i64 { chrono::Utc::now().timestamp() }

/// Run the delegation and return the JSON result for the parent model.
/// Boxed with an explicit `Send` bound: a child turn can reach this tool again
/// (it does not, children never get it), and the erased type breaks that cycle.
pub(crate) fn delegate<'a>(args: &'a Value, config: Config, options: crate::models::GenerationOptions, profile_root: &'a Path, workspace: &'a Path, native_enrolled: bool, processes: Option<crate::processes::Terminals>,
    runtime: Arc<crate::plugins::PluginRuntime>, events: &'a Sender<Event>, cancel: CancellationToken) -> Pin<Box<dyn Future<Output = Value> + Send + 'a>> {
    Box::pin(delegate_inner(args, config, options, profile_root, workspace, native_enrolled, processes, runtime, events, cancel))
}
async fn delegate_inner(args: &Value, config: Config, options: crate::models::GenerationOptions, profile_root: &Path, workspace: &Path, native_enrolled: bool, processes: Option<crate::processes::Terminals>,
    runtime: Arc<crate::plugins::PluginRuntime>, events: &Sender<Event>, cancel: CancellationToken) -> Value {
    let tasks = match validate_tasks(args) { Ok(tasks) => tasks, Err(error) => return error };
    let delegation = uuid_like();
    let count = tasks.len();
    let mut progress: Vec<Progress> = tasks.iter().enumerate().map(|(i, (goal, _))| Progress {
        id: format!("{delegation}-{i}"), delegation_id: delegation.clone(), goal: goal.clone(), status: "queued".into(), task_index: i, task_count: count,
        started_at: now(), updated_at: now(), session_dir: profile_root.join("subagents").join(format!("{delegation}-{i}")), model: config.model.clone(), ..Default::default()
    }).collect();
    for p in &progress { save_outcome(profile_root, p); let _ = events.send(Event::Subagent(p.clone())).await; }
    let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT));
    let runs = tasks.into_iter().zip(progress.iter_mut()).map(|((goal, context), progress)| {
        let (config, options, semaphore, cancel, processes) = (config.clone(), options.clone(), semaphore.clone(), cancel.clone(), processes.clone());
        let runtime = runtime.clone();
        async move {
            let _permit = semaphore.acquire().await;
            if crate::hosted_effects::check().is_err() {
                progress.status = "interrupted".into();
                return;
            }
            run_child(goal, context, progress, config, options, profile_root, workspace, native_enrolled, processes, runtime, events, cancel).await;
        }
    });
    futures_util::future::join_all(runs).await;
    json!({"delegation_id": delegation, "results": progress.iter().map(|p| json!({"task_index":p.task_index,"goal":p.goal,"status":p.status,"summary":p.summary,"tool_calls":p.tool_count})).collect::<Vec<_>>()})
}

fn validate_tasks(args: &Value) -> Result<Vec<(String, String)>, Value> {
    let tasks = args.get("tasks").and_then(Value::as_array)
        .filter(|tasks| !tasks.is_empty())
        .ok_or_else(|| json!({"error":"Give at least one task with a goal"}))?;
    if tasks.len() > MAX_TASKS { return Err(json!({"error":format!("At most {MAX_TASKS} tasks per delegation")})); }
    tasks.iter().enumerate().map(|(task_index, task)| {
        let goal = task.get("goal").and_then(Value::as_str).map(str::trim).filter(|goal| !goal.is_empty())
            .ok_or_else(|| json!({"error":"Each task must have a nonempty string goal", "task_index":task_index}))?;
        let context = task.get("context").and_then(Value::as_str).unwrap_or_default().trim();
        Ok((goal.to_owned(), context.to_owned()))
    }).collect()
}

#[cfg(test)]
#[test]
fn delegation_tasks_validate_before_normalizing() {
    for args in [json!({}), json!({"tasks":null}), json!({"tasks":{}}), json!({"tasks":[]})] {
        assert!(validate_tasks(&args).unwrap_err().get("error").is_some());
    }
    for invalid in [json!(null), json!([]), json!({}), json!({"goal": 42}), json!({"goal": "  \n "})] {
        let error = validate_tasks(&json!({"tasks":[{"goal":"first"}, invalid, {"goal":"last"}]})).unwrap_err();
        assert!(error.get("error").is_some());
        assert_eq!(error["task_index"], 1);
    }
    let oversized = json!({"tasks": vec![json!({}); MAX_TASKS + 1]});
    let error = validate_tasks(&oversized).unwrap_err();
    assert!(error["error"].as_str().unwrap().contains("At most"));
    assert!(error.get("task_index").is_none());
    assert_eq!(validate_tasks(&json!({"tasks":[
        {"goal":" first ", "context":" context "}, {"goal":"second", "context":42}
    ]})).unwrap(), vec![("first".into(), "context".into()), ("second".into(), "".into())]);
}

/// The model wrote the goal and context. Expanded, their @-references would read files outside the
/// workspace and fetch links without approval; the subagent's tools are confined and approved.
fn child_prompt(goal: &str, context: &str) -> String {
    crate::references::inert(&format!("You are a subagent working for Hermes on one task. Work independently with your tools, then end with a concise final answer for the parent agent.\n\nGoal: {goal}{}",
        if context.is_empty() { String::new() } else { format!("\n\nContext:\n{context}") }))
}

#[cfg(test)]
#[test]
fn a_child_cut_short_by_a_restart_reads_interrupted() {
    let profile = tempfile::tempdir().unwrap();
    let finished = Progress { id: "d-0".into(), delegation_id: "d".into(), status: "completed".into(), summary: Some("done".into()), ..Default::default() };
    let running = Progress { id: "d-1".into(), delegation_id: "d".into(), task_index: 1, status: "running".into(), ..Default::default() };
    let queued = Progress { id: "d-2".into(), delegation_id: "d".into(), task_index: 2, status: "queued".into(), ..Default::default() };
    for outcome in [&finished, &running, &queued] { save_outcome(profile.path(), outcome); }
    let read = outcomes(profile.path());
    assert_eq!(read.len(), 3, "every record is read back");
    assert_eq!(read.iter().find(|o| o.id == "d-0").unwrap().status, "completed", "a finished child keeps its status");
    assert_eq!(read.iter().find(|o| o.id == "d-1").unwrap().status, "interrupted", "running work a restart cut short is interrupted");
    assert_eq!(read.iter().find(|o| o.id == "d-2").unwrap().status, "interrupted", "queued work a restart never started is interrupted");
}

#[cfg(test)]
#[test]
fn a_torn_or_foreign_record_is_skipped_rather_than_failing_the_read() {
    let profile = tempfile::tempdir().unwrap();
    let outcome = Progress { id: "d-0".into(), delegation_id: "d".into(), status: "completed".into(), ..Default::default() };
    save_outcome(profile.path(), &outcome);
    let dir = profile.path().join("subagents");
    std::fs::write(dir.join("d-9.outcome.json"), b"{\"id\":\"d-9\",").unwrap();
    std::fs::write(dir.join("notes.txt"), b"unrelated").unwrap();
    std::fs::create_dir_all(dir.join("d-8")).unwrap();
    let read = outcomes(profile.path());
    assert_eq!(read.len(), 1, "only the well-formed record is returned: {read:?}");
    assert_eq!(read[0].id, "d-0");
}

#[cfg(test)]
#[test]
fn a_profile_that_never_delegated_reads_no_outcomes() {
    let profile = tempfile::tempdir().unwrap();
    assert!(outcomes(profile.path()).is_empty(), "an absent subagents folder is empty, not an error");
}

#[cfg(test)]
#[test]
fn a_subagent_prompt_reads_no_files_or_links() {
    let prompt = child_prompt("Summarize @file:/Users/someone/Documents/plan.txt", "Also @url:https://example.com/ and @diff");
    assert!(crate::references::parse(&prompt).is_empty(), "{prompt}");
    assert!(prompt.contains("plan.txt") && prompt.contains("example.com"));
}

fn uuid_like() -> String {
    let mut b = [0u8; 6];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).expect("system RNG");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[allow(clippy::too_many_arguments)]
async fn run_child(goal: String, context: String, progress: &mut Progress, config: Config, options: crate::models::GenerationOptions, profile_root: &Path, workspace: &Path, native_enrolled: bool, processes: Option<crate::processes::Terminals>,
    runtime: Arc<crate::plugins::PluginRuntime>, events: &Sender<Event>, cancel: CancellationToken) {
    let fail = |p: &mut Progress, why: String| { p.status = "failed".into(); p.summary = Some(why); p.updated_at = now(); };
    if let Err(e) = std::fs::create_dir_all(&progress.session_dir) { fail(progress, e.to_string()); let _ = events.send(Event::Subagent(progress.clone())).await; return; }
    let mut child = match Session::open_for_profile_with_enrollment(&progress.session_dir, Some(workspace), profile_root, native_enrolled) { Ok(s) => s, Err(e) => { fail(progress, format!("{e:#}")); let _ = events.send(Event::Subagent(progress.clone())).await; return; } };
    child.set_plugin_runtime(runtime);
    child.child = true;
    if let Some(terminals) = processes { child.enable_child_processes(terminals); }
    progress.status = "running".into(); progress.updated_at = now();
    let _ = events.send(Event::Subagent(progress.clone())).await;
    let prompt = child_prompt(&goal, &context);
    let (tx, rx) = async_channel::unbounded();
    let parent = events.clone();
    let mut live = progress.clone();
    let forward = tokio::spawn(async move {
        while let Ok(event) = rx.recv().await {
            match event {
                Event::Approval { call, answer } => { let _ = parent.send(Event::Approval { call, answer }).await; }
                Event::Snapshot(history) => if let Some(turn) = history.turns.last() {
                    let calls: Vec<_> = turn.entries.iter().filter_map(|e| if let Entry::Assistant { calls, .. } = e { Some(calls) } else { None }).flatten().collect();
                    let done = turn.entries.iter().filter(|e| matches!(e, Entry::Tool { .. })).count();
                    live.tool_count = calls.len();
                    live.current_tool = calls.get(done).map(|c| c.name.clone());
                    if let Some(Entry::Assistant { text, .. }) = turn.entries.iter().rev().find(|e| matches!(e, Entry::Assistant { text, .. } if !text.is_empty())) {
                        live.preview = text.chars().rev().take(220).collect::<Vec<_>>().into_iter().rev().collect();
                    }
                    live.updated_at = now();
                    let _ = parent.send(Event::Subagent(live.clone())).await;
                },
                Event::Text(_) | Event::Warning(_) | Event::Subagent(_) | Event::MemoryRecall(_) | Event::Clarification { .. } | Event::Correction { .. } => {}
            }
        }
    });
    let result = if let Some(expires_at_ms) = crate::hosted_effects::expires_at_ms() {
        let controls = crate::TurnControls {
            volatile_history: true,
            hosted_lease_expires_at_ms: Some(expires_at_ms),
            ..Default::default()
        };
        child.run_controlled_turn(config, options, prompt, vec![], tx, cancel, controls).await
    } else {
        child.turn_with_options(config, options, prompt, vec![], tx, cancel).await
    };
    let _ = forward.await;
    let turn = child.history().turns.last().cloned();
    progress.tool_count = turn.as_ref().map_or(0, |t| t.entries.iter().filter(|e| matches!(e, Entry::Tool { .. })).count());
    progress.current_tool = None; progress.updated_at = now();
    let answer = turn.as_ref().and_then(|t| t.entries.iter().rev().find_map(|e| match e { Entry::Assistant { text, .. } if !text.trim().is_empty() => Some(text.clone()), _ => None }));
    match (result, turn.map(|t| t.status)) {
        (Ok(()), Some(Status::Complete)) => { progress.status = "completed".into(); progress.summary = answer.or(Some("(no answer)".into())); }
        (_, Some(Status::Interrupted)) => { progress.status = "interrupted".into(); progress.summary = answer; }
        (Err(e), _) => fail(progress, format!("{e:#}")),
        (_, Some(Status::Failed(why))) => fail(progress, why),
        _ => fail(progress, "The subagent stopped without an answer".into()),
    }
    save_outcome(profile_root, progress);
    let _ = events.send(Event::Subagent(progress.clone())).await;
}
