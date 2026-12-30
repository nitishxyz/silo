use std::{
    io::{self, IsTerminal},
    process::{Command, Stdio},
};

use anyhow::{Result, bail};
use otto_llm::{
    auth::AuthMode,
    providers::{IDS, LoginMode, Providers},
};

use crate::{AuthCommand, LoginArgs, prompt};

pub async fn run(command: AuthCommand, providers: &Providers) -> Result<()> {
    match command {
        AuthCommand::Login(args) => login(args, providers).await,
        AuthCommand::Logout { provider } => {
            providers.logout(&provider)?;
            eprintln!("Removed stored credentials for {provider}. Environment API keys are unchanged.");
            Ok(())
        }
        AuthCommand::Context { model, tokens } => {
            let (provider, id) = model.split_once('/').map_or((model.as_str(), None), |(p, m)| (p, Some(m)));
            let tokens = match tokens.as_str() {
                "default" => None,
                n => Some(n.replace('_', "").parse::<u64>().map_err(|_| anyhow::anyhow!("give a number of tokens, or `default`"))?),
            };
            providers.set_context_window(provider, id, tokens)?;
            match tokens {
                Some(n) => eprintln!("Context window of {model}: {n} tokens. Sessions already open keep theirs until the daemon restarts."),
                None => eprintln!("Context window of {model}: back to the default."),
            }
            Ok(())
        }
        AuthCommand::Status => {
            providers.discover_local().await;
            println!("PROVIDER\tMODE\tSIGNED IN\tEXPIRES (unix ms)\tACCOUNT\tENDPOINT\tEMAIL");
            for status in providers.status() {
                if let Some(error) = status.error {
                    bail!("{error}");
                }
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    status.provider,
                    status.mode.as_deref().unwrap_or("-"),
                    if status.signed_in { "yes" } else { "no" },
                    status.expires_at_ms.map_or_else(|| "-".into(), |v| v.to_string()),
                    status.account_id.as_deref().unwrap_or("-"),
                    status.base_url.as_deref().unwrap_or("-"),
                    status.email.as_deref().unwrap_or("-")
                );
            }
            Ok(())
        }
    }
}

async fn login(args: LoginArgs, providers: &Providers) -> Result<()> {
    let provider = match args.provider {
        Some(provider) => provider,
        None => prompt(&format!("Provider ({})", IDS.join("/")), false).await?,
    };
    if !otto_llm::providers::IDS.contains(&provider.as_str()) {
        bail!("unknown provider {provider}; choose one of {}", otto_llm::providers::IDS.join(", "));
    }
    let modes = providers.login_modes(&provider);
    let subscription = modes.contains(&AuthMode::Subscription);
    // Anthropic or OpenAI behind another address: with a key, never a subscription's tokens.
    let gateway = args.base_url.as_deref().is_some_and(|u| !u.trim().is_empty()) && otto_llm::compat::dialect(&provider).is_none();
    if gateway && (args.subscription || args.max || args.console || args.device) {
        bail!("--base-url needs an API key; subscriptions always use {provider}'s own address");
    }
    // Local and custom servers: where they listen, else their environment override.
    if let Some(url) = &args.base_url {
        providers.set_base_url(&provider, Some(url))?;
    } else if let Some(default) = providers.base_url(&provider).or_else(|| (provider == "custom").then(String::new))
        && otto_llm::compat::dialect(&provider).is_some_and(|d| d.discovery.is_some())
        && args.api_key.is_none()
    {
        let url = prompt(&format!("Base URL [{default}]"), false).await?;
        if !url.is_empty() {
            providers.set_base_url(&provider, Some(&url))?;
        } else if default.is_empty() {
            bail!("{provider} needs a base URL");
        }
    }
    let mut mode = if args.api_key.is_some() || gateway {
        LoginMode::ApiKey
    } else if args.device {
        LoginMode::Device
    } else if args.max {
        LoginMode::Max
    } else if args.console {
        LoginMode::Console
    } else if args.subscription {
        LoginMode::Subscription
    } else if !subscription {
        LoginMode::ApiKey
    } else if !modes.contains(&AuthMode::ApiKey) {
        LoginMode::Subscription
    } else {
        match prompt("Mode (subscription/api-key)", false).await?.as_str() {
            "subscription" | "" => LoginMode::Subscription,
            "api-key" => LoginMode::ApiKey,
            _ => bail!("choose subscription or api-key"),
        }
    };
    if mode == LoginMode::Subscription && !browser_available() {
        if providers.has_device_login(&provider) {
            mode = LoginMode::Device;
        } else if providers.has_paste_login(&provider) {
            mode = LoginMode::Paste;
        }
    }
    let notice = match provider.as_str() {
        "antigravity" => Some("Google's Antigravity terms forbid third-party use. Your Google account may be suspended."),
        otto_llm::google::plan::PROVIDER => {
            Some("On this plan Google logs prompts, code and responses, and people may review them to improve its models.")
        }
        _ => None,
    };
    if let Some(notice) = notice.filter(|_| mode != LoginMode::ApiKey) {
        eprintln!("{notice}");
        if !matches!(prompt("Continue? [y/N]", false).await?.to_ascii_lowercase().as_str(), "y" | "yes") {
            bail!("cancelled");
        }
    }
    // A provider that signs in with the user's own OAuth client.
    if let Some(saved) = providers.login_client(&provider).filter(|_| mode != LoginMode::ApiKey) {
        let label = if saved.is_empty() { "OAuth client ID".to_owned() } else { format!("OAuth client ID [{saved}]") };
        let id = Some(prompt(&label, false).await?).filter(|id| !id.is_empty()).unwrap_or_else(|| saved.clone());
        let label = if id == saved && !saved.is_empty() { "Client secret (empty keeps the saved one)" } else { "Client secret" };
        providers.set_login_client(&provider, &id, &prompt(label, true).await?)?;
    }
    let mut flow = providers.begin_login(&provider, mode).await?;
    if let Some(url) = &flow.url {
        eprintln!("Open: {url}");
        if !open_browser(url) && flow.user_code.is_none() && mode == LoginMode::Subscription && providers.has_device_login(&provider) {
            drop(flow);
            flow = providers.begin_login(&provider, LoginMode::Device).await?;
            if let Some(url) = &flow.url {
                eprintln!("Open: {url}");
            }
        }
    }
    if let Some(code) = &flow.user_code {
        eprintln!("Device code: {code}");
    }
    let input = if mode == LoginMode::ApiKey {
        match args.api_key.filter(|key| !key.is_empty()) {
            Some(key) => key,
            None if otto_llm::compat::dialect(&provider).is_some_and(|d| !d.key_required) => prompt("API key (optional)", true).await?,
            None => prompt("API key", true).await?,
        }
    } else if flow.needs_input() {
        prompt("Paste code or URL", false).await?
    } else {
        String::new()
    };
    providers.complete_login(flow, &input).await?;
    // Said every time: an address set earlier gets this key too.
    if mode == LoginMode::ApiKey
        && let Some(url) = providers.base_url(&provider).filter(|_| otto_llm::compat::dialect(&provider).is_none())
    {
        eprintln!("Requests go to {url} (`--base-url=` goes back to {provider}'s own).");
    }
    match providers.status().into_iter().find(|s| s.provider == provider).and_then(|s| s.plan) {
        Some(plan) => eprintln!("Signed in to {provider} ({plan})."),
        None => eprintln!("Signed in to {provider}."),
    }
    Ok(())
}

fn browser_available() -> bool {
    io::stdin().is_terminal() && (cfg!(target_os = "macos") || std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some())
}
fn open_browser(url: &str) -> bool {
    if !browser_available() {
        return false;
    }
    Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" })
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}
