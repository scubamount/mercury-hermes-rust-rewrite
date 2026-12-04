//! Headless native chat: discover the profile's owner, attach to a session and stream one turn.
//! The same `OwnerConnection` and `GatewayClient` the desktop uses, without the desktop.

use super::{Session, discover};
use crate::client::{ClientMessage, ClientOptions, GatewayClient};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{IsTerminal, Read, Write},
    path::PathBuf,
    time::Duration,
};

const HELP: &str = "Headless native chat in a running profile

hermes-gateway gateway chat [--data-dir PATH] [--session ID] [--title TITLE] [MESSAGE]
hermes-gateway gateway chat --session ID --history [--data-dir PATH]
hermes-gateway gateway chat --history --data-dir PATH        (lists saved chats)

Options:
  --data-dir PATH     Profile data directory (default: HERMES_RUST_DATA_DIR or the platform default)
  --session ID        Attach to this saved chat instead of creating one
  --title TITLE       Title for a newly created chat
  --history           Print the chat's saved transcript as JSON, or list chats when no --session
  --model MODEL       Model for a newly created chat
  --timeout SECONDS   Wait for the turn to finish (default: 600)
  -h, --help          Show this help

MESSAGE may also be piped on stdin. A tool approval prompt is listed and left for the caller;
this client never answers approvals.";

async fn connect(root: &PathBuf) -> Result<(GatewayClient, String)> {
    let root = fs::canonicalize(root).with_context(|| {
        format!(
            "The profile directory {} does not exist; pass --data-dir or set HERMES_RUST_DATA_DIR",
            root.display()
        )
    })?;
    let owner = discover(&root).await?
        .with_context(|| format!("No gateway owns this profile ({}). Start Mercury or `hermes-gateway gateway run --data-dir {}` first.", root.display(), root.display()))?;
    ensure!(
        owner.is_native(),
        "The headless chat client needs the native profile gateway"
    );
    let client = GatewayClient::new(ClientOptions::default());
    owner
        .connect(&client)
        .await
        .context("Could not attach to the profile gateway")?;
    Ok((client, root.display().to_string()))
}

pub(super) async fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let mut root = None;
    let mut session = None;
    let mut title = None;
    let mut model = None;
    let mut history = false;
    let mut timeout = 600u64;
    let mut message: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                root = Some(PathBuf::from(
                    args.next().context("--data-dir requires a path")?,
                ))
            }
            "--session" => session = Some(args.next().context("--session requires an id")?),
            "--title" => title = Some(args.next().context("--title requires text")?),
            "--model" => model = Some(args.next().context("--model requires an id")?),
            "--history" => history = true,
            "--timeout" => {
                timeout = args
                    .next()
                    .context("--timeout requires seconds")?
                    .parse()
                    .context("--timeout must be whole seconds")?;
                ensure!(
                    (1..=86_400).contains(&timeout),
                    "--timeout must be between 1 and 86400 seconds"
                );
            }
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            flag if flag.starts_with("--") => bail!("Unknown chat option {flag}. Use --help"),
            // Ordinary words, including leading flags after `--`, are the message.
            word => message.push(word.to_owned()),
        }
    }
    let root = match root {
        Some(root) => root,
        None => Session::default_dir()?,
    };
    let (client, profile) = connect(&root).await?;

    if history && session.is_none() {
        let listed = client
            .request("session.list", json!({"scope":"stored","limit":200}))
            .await?;
        let rows = listed["sessions"].as_array().cloned().unwrap_or_default();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"profile":profile,"sessions":rows}))?
        );
        client.close();
        return Ok(());
    }

    let session_id = match session {
        Some(id) => {
            client
                .request(
                    "session.resume",
                    json!({"session_id":id,"omit_messages":true}),
                )
                .await
                .with_context(|| format!("Could not attach to chat {id}"))?;
            id
        }
        None => {
            let mut params =
                json!({"request_id":format!("headless-{}", crate::new_id()), "source":"cli"});
            if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
                params["title"] = json!(title);
            }
            if let Some(model) = model {
                params["model"] = json!(model);
            }
            let created = client.request("session.create", params).await?;
            created["session_id"]
                .as_str()
                .context("session.create returned no id")?
                .to_owned()
        }
    };

    if history {
        let transcript = client
            .request("session.history", json!({"session_id":session_id}))
            .await?;
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"profile":profile,"session_id":session_id,"transcript":transcript})
            )?
        );
        client.close();
        return Ok(());
    }

    if message.is_empty() && !std::io::stdin().is_terminal() {
        let mut piped = String::new();
        std::io::stdin().read_to_string(&mut piped)?;
        if !piped.trim().is_empty() {
            message = piped.trim().lines().map(str::to_owned).collect();
        }
    }
    ensure!(
        !message.is_empty(),
        "Pass a message, or pipe one on stdin. Use --help"
    );
    let text = message.join(" ");

    let mut events = client.subscribe();
    let submission = format!("headless-{}", crate::new_id());
    let admitted = client
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":submission,"text":text}),
        )
        .await?;
    let admission = admitted["admission_id"]
        .as_str()
        .context("prompt.submit returned no admission id")?
        .to_owned();
    // The admission is printed to stderr, so `chat ... > reply.txt` keeps stdout to the reply alone.
    eprintln!("session {session_id}  admission {admission}");

    let outcome = tokio::time::timeout(Duration::from_secs(timeout), async {
        loop {
            let ClientMessage::Event(event) = events.recv().await? else { continue };
            if event["session_id"].as_str().is_some_and(|id| id != session_id) { continue; }
            match event["type"].as_str() {
                Some("message.delta") => {
                    if let Some(delta) = event["payload"]["text"].as_str() { print!("{delta}"); std::io::stdout().flush()?; }
                }
                Some("approval.request") => {
                    let payload = &event["payload"];
                    eprintln!("\nApproval pending: {} {} (answer it in Mercury: approval.respond prompt_id {})",
                        payload["tool_name"].as_str().unwrap_or("tool"),
                        payload["summary"].as_str().or_else(|| payload["arguments"].as_str()).unwrap_or(""),
                        payload["prompt_id"].as_str().unwrap_or("?"));
                }
                Some("message.complete") => {
                    let payload = &event["payload"];
                    return Ok::<Value, anyhow::Error>(payload.clone());
                }
                _ => {}
            }
        }
    })
    .await
    .with_context(|| format!("No finished turn after {timeout}s; check the chat with `--session {session_id} --history` before resending"))?;
    let payload = outcome?;
    println!();
    let receipt = client
        .request(
            "prompt.receipt",
            json!({"session_id":session_id,"admission_id":admission,"include_result":true}),
        )
        .await?;
    let status = payload["status"]
        .as_str()
        .unwrap_or_else(|| receipt["status"].as_str().unwrap_or("unknown"));
    let error = payload["error"].as_str().filter(|error| !error.is_empty());
    eprintln!(
        "turn {status}  receipt {}",
        receipt["status"].as_str().unwrap_or("unknown")
    );
    client.close();
    // The engine reports why in `error`; a bare "the turn ended as error" hides the provider fault.
    if let Some(error) = error {
        bail!("The turn ended as {status}: {error}");
    }
    ensure!(
        matches!(status, "complete" | "interrupted"),
        "The turn ended as {status}"
    );
    Ok(())
}
