//! Manual smoke test against a real `pi --mode rpc` on this machine.
//!
//! Run: `cargo run -p pi-rpc --example real_pi -- [cwd]`
//!
//! Performs a `get_state` round trip (no LLM/auth needed), then optionally a
//! one-shot prompt + agent_settled wait if PI_SMOKE_PROMPT is set. Exits 0 on
//! success.

use std::time::Duration;

use pi_rpc::client::PiClient;
use pi_rpc::protocol::{Command, RpcRecord};

fn main() -> anyhow::Result<()> {
    let cwd = std::env::args()
        .nth(1)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().expect("cwd"));

    println!(
        "pi version: {:?}",
        pi_rpc::client::probe_pi_install(None, &pi_rpc::client::PiSelection::default())
    );
    println!(
        "scanned installs: {:?}",
        pi_rpc::client::scan_pi_installs()
    );
    println!("spawning pi --mode rpc in {} ...", cwd.display());

    let mut args = vec!["--no-session".to_string()];
    if let Ok(extra) = std::env::var("PI_SMOKE_ARGS") {
        println!("-- PI_SMOKE_ARGS: {extra}");
        args.extend(extra.split_whitespace().map(str::to_string));
    }
    let config = pi_rpc::client::PiProcessConfig::new(&cwd).with_args(args);
    let client = PiClient::spawn(&config)?;
    let subscriber = client.subscribe();

    println!("-- get_state --");
    let response = client.request(Command::GetState)?;
    if let Some(Ok(Some(commands))) = client
        .request(Command::GetCommands)
        .ok()
        .map(|r| r.data_as::<pi_rpc::protocol::AvailableCommands>())
    {
        println!(
            "-- commands ({}) : {}",
            commands.commands.len(),
            commands
                .commands
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!("success={} command={}", response.success, response.command);
    println!("data: {}", serde_json::to_string_pretty(&response.data)?);
    if !response.success {
        anyhow::bail!("get_state failed: {:?}", response.error);
    }

    if let Ok(session_path) = std::env::var("PI_SMOKE_SESSION") {
        println!("-- switch_session: {session_path} --");
        let switched = client.request(Command::SwitchSession {
            session_path: session_path.clone(),
        })?;
        anyhow::ensure!(
            switched.success,
            "switch_session failed: {:?}",
            switched.error
        );
        let entries = client.request(Command::GetEntries { since: None })?;
        anyhow::ensure!(entries.success, "get_entries failed: {:?}", entries.error);
        let payload = entries
            .data_as::<pi_rpc::protocol::SessionEntries>()?
            .expect("entries payload present");
        println!(
            "restored {} entries, leafId {:?}",
            payload.entries.len(),
            payload.leaf_id
        );
        for entry in payload.entries.iter().take(3) {
            println!(
                "  entry {} type={} role={:?}",
                entry.id,
                entry.entry_type,
                entry.message.as_ref().map(|m| m.role_name())
            );
        }
    }

    if let Ok(prompt) = std::env::var("PI_SMOKE_PROMPT") {
        println!("-- prompt: {prompt} --");
        let response = client.request(Command::Prompt {
            message: prompt,
            images: None,
            streaming_behavior: None,
        })?;
        println!("accepted: {}", response.success);

        let mut text = String::new();
        loop {
            match subscriber.recv_timeout(Duration::from_secs(120))? {
                pi_rpc::client::ClientEvent::Record(RpcRecord::Event(event)) => match event {
                    pi_rpc::protocol::Event::MessageUpdate {
                        assistant_message_event:
                            pi_rpc::protocol::AssistantMessageEvent::TextDelta { delta, .. },
                        ..
                    } => {
                        text.push_str(&delta);
                        print!("{delta}");
                    }
                    pi_rpc::protocol::Event::AgentSettled { aborted } => {
                        println!("\n-- agent settled (aborted={aborted}) --");
                        break;
                    }
                    _ => {}
                },
                pi_rpc::client::ClientEvent::Disconnected(reason) => {
                    anyhow::bail!("disconnected: {reason:?}");
                }
                _ => {}
            }
        }
        println!("streamed text: {text}");
    }

    client.shutdown();
    println!("-- done --");
    Ok(())
}
