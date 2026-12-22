use std::{env, path::PathBuf, process::ExitCode, time::Duration};

use reqwest::{Client, Url, redirect};
use serde::Deserialize;
use spelter::{Error, Result};
use spelter_cloudflare::{Cloudflare, D1State, Release};

fn required(name: &str) -> Result<String> {
    env::var(name)
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::invalid(format!("missing {name}")))
}

#[derive(Deserialize)]
struct Identity {
    value: String,
}

async fn identity(client: Client, audience: String) -> Result<String> {
    let url = Url::parse(&required("ACTIONS_ID_TOKEN_REQUEST_URL")?)?;
    if url.scheme() != "https"
        || !url
            .host_str()
            .is_some_and(|host| host.ends_with(".actions.githubusercontent.com"))
    {
        return Err(Error::invalid(
            "expected a GitHub Actions identity endpoint",
        ));
    }
    let response = client
        .get(url)
        .query(&[("audience", audience)])
        .bearer_auth(required("ACTIONS_ID_TOKEN_REQUEST_TOKEN")?)
        .send()
        .await
        .map_err(|_| Error::msg("could not reach GitHub Actions for a state token"))?;
    if !response.status().is_success() {
        return Err(Error::msg(format!(
            "GitHub Actions refused the state token ({})",
            response.status()
        )));
    }
    let token: Identity = response
        .json()
        .await
        .map_err(|_| Error::msg("invalid identity response"))?;
    Ok(token.value)
}

async fn run() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let first = args.next();
    let offline = first.as_deref() == Some(std::ffi::OsStr::new("--check"));
    let dir = if offline { args.next() } else { first };
    let (Some(dir), None) = (dir, args.next()) else {
        return Err(Error::invalid(
            "usage: spelter-publish [--check] <release-directory>",
        ));
    };
    let stack = required("SPELTER_STACK")?;
    let domain = required("SPELTER_DOMAIN")?;
    let release = Release::load(&PathBuf::from(dir), &stack, &domain)?;
    let receipt = release.verify()?;
    if offline {
        println!("{}", serde_json::to_string_pretty(&receipt)?);
        return Ok(());
    }
    println!(
        "Lean verified the {stack} binding contract with policy {}",
        receipt["policy"]
    );
    let account = required("CLOUDFLARE_ACCOUNT_ID")?;
    required("CLOUDFLARE_ZONE_ID")?;
    let origin = required("SPELTER_STATE_URL")?;
    let client = Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    let audience = origin.clone();
    let state = D1State::github(&origin, move || {
        Box::pin(identity(client.clone(), audience.clone()))
    })?;
    let result = release
        .publish(
            Cloudflare::with_token_env("CLOUDFLARE_API_TOKEN"),
            state,
            &account,
        )
        .await?;
    println!("Lean approved the locked production plan");
    for (resource, action) in &result.changes {
        println!("{resource} {}", action.done());
    }
    println!("Worker version {}", result.output::<String>("version")?);
    println!("Deployment digest {}", result.output::<String>("digest")?);
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("publish failed: {error}");
            ExitCode::FAILURE
        }
    }
}
