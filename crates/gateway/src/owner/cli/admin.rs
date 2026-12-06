//! Headless administration for a running profile: list profiles, chats, routines and tools, and
//! apply the supported changes through the same owner actions the desktop uses.

use super::{Session, discover};
use crate::client::{ClientOptions, GatewayClient};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{IsTerminal, Write},
    path::PathBuf,
};

const HELP: &str = "Headless administration for a running native profile

hermes-gateway gateway admin profiles [--data-dir PATH]
hermes-gateway gateway admin profile NAME [--data-dir PATH]
hermes-gateway gateway admin chats [--scope stored|live] [--limit N] [--data-dir PATH]
hermes-gateway gateway admin archive ID [--unarchive] [--data-dir PATH]
hermes-gateway gateway admin delete ID --yes [--data-dir PATH]
hermes-gateway gateway admin routines [--data-dir PATH]
hermes-gateway gateway admin routine NAME --action list|pause|resume|run|remove [--data-dir PATH]
hermes-gateway gateway admin routine --create NAME --prompt TEXT --schedule CRON [--data-dir PATH]
hermes-gateway gateway admin tools [--data-dir PATH]
hermes-gateway gateway admin status [--data-dir PATH]

Every command connects to the private owner of the given profile, the same authority the desktop
uses, and prints the owner's JSON reply. `delete` is destructive and needs --yes.";

fn require(value: Option<String>, flag: &str) -> Result<String> {
    value
        .filter(|value| !value.trim().is_empty())
        .with_context(|| format!("{flag} is required"))
}

pub(super) async fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let command = args.next().unwrap_or_else(|| "--help".to_owned());
    if matches!(command.as_str(), "--help" | "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let mut root = None;
    let mut scope = None;
    let mut limit = None;
    let mut unarchive = false;
    let mut yes = false;
    let mut action = None;
    let mut schedule = None;
    let mut prompt = None;
    let mut operands = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                root = Some(PathBuf::from(
                    args.next().context("--data-dir requires a path")?,
                ))
            }
            "--scope" => scope = Some(args.next().context("--scope requires stored or live")?),
            "--limit" => {
                limit = Some(
                    args.next()
                        .context("--limit requires a number")?
                        .parse::<u64>()
                        .context("--limit must be a whole number")?,
                )
            }
            "--unarchive" => unarchive = true,
            "--yes" | "-y" => yes = true,
            "--action" => action = Some(args.next().context("--action requires a value")?),
            "--schedule" => {
                schedule = Some(
                    args.next()
                        .context("--schedule requires a cron expression")?,
                )
            }
            "--prompt" => prompt = Some(args.next().context("--prompt requires text")?),
            "--create" => operands.push("--create".to_owned()),
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            flag if flag.starts_with("--") => bail!("Unknown admin option {flag}. Use --help"),
            word => operands.push(word.to_owned()),
        }
    }
    let created = operands.iter().any(|word| word == "--create");
    operands.retain(|word| word != "--create");
    let root = match root {
        Some(root) => root,
        None => Session::default_dir()?,
    };
    let root = fs::canonicalize(&root).with_context(|| {
        format!(
            "The profile directory {} does not exist; pass --data-dir or set HERMES_RUST_DATA_DIR",
            root.display()
        )
    })?;
    let owner = discover(&root).await?
        .with_context(|| format!("No gateway owns this profile ({}). Start Mercury or `hermes-gateway gateway run --data-dir {}` first.", root.display(), root.display()))?;
    ensure!(
        owner.is_native(),
        "Administration needs the native profile gateway"
    );
    let client = GatewayClient::new(ClientOptions::default());
    owner
        .connect(&client)
        .await
        .context("Could not attach to the profile gateway")?;

    let (method, params) = match (command.as_str(), operands.as_slice()) {
        ("profiles", []) => ("profiles.list", json!({})),
        ("profile", [name]) => ("profiles.describe", json!({"name":name})),
        ("chats", []) => (
            "session.list",
            json!({"scope":scope.unwrap_or_else(|| "stored".into()),"limit":limit.unwrap_or(200)}),
        ),
        ("archive", [id]) => (
            "session.archive",
            json!({"session_id":id,"archived":!unarchive}),
        ),
        ("delete", [id]) => {
            ensure!(yes, "delete is destructive and needs --yes");
            ("session.delete", json!({"session_id":id}))
        }
        ("routines", []) => ("cron.manage", json!({"action":"list"})),
        // Before the action arm: `--create NAME` also has one operand.
        ("routine", [name]) if created => (
            "cron.manage",
            json!({"action":"create","name":name,
                "prompt":require(prompt, "--prompt")?, "schedule":require(schedule, "--schedule")?}),
        ),
        ("routine", []) if created => bail!("--create needs a NAME"),
        ("routine", [name]) => {
            let action = action.unwrap_or_else(|| "list".into());
            ensure!(
                matches!(
                    action.as_str(),
                    "list" | "pause" | "resume" | "run" | "remove"
                ),
                "routine --action must be list, pause, resume, run or remove"
            );
            ("cron.manage", json!({"action":action,"name":name}))
        }
        ("tools", []) => ("tools.list", json!({})),
        ("status", []) => ("setup.status", json!({})),
        _ => bail!("Unknown or incomplete admin command. Use --help"),
    };
    let reply: Value = client
        .request(method, params)
        .await
        .with_context(|| format!("{method} failed"))?;
    client.close();
    // A JSON document per command keeps this pipeable; --yes is the only confirmation gate.
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{}", serde_json::to_string_pretty(&reply)?)?;
    if stdout.is_terminal() { /* the formatted JSON already ended with a newline */ }
    Ok(())
}
