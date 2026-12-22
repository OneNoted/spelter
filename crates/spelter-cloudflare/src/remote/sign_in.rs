use std::collections::BTreeSet;
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use spelter::{Error, Result};

use super::api::Api;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Signer {
    /// An API token from this environment variable.
    Token(String),
    Wrangler,
}

pub(crate) struct SignedIn {
    pub(crate) token: String,
    pub(crate) by: Signer,
}

pub(crate) struct Wrangler {
    command: Command,
    within: Duration,
}

pub(crate) fn sign_in_as(
    named: Option<&str>,
    token: Option<String>,
    wrangler: Option<impl FnOnce() -> Wrangler>,
) -> Result<SignedIn> {
    let variable = named.unwrap_or("CLOUDFLARE_API_TOKEN");
    let wrangler = wrangler.filter(|_| named.is_none());
    sign_in(variable, token, wrangler.map(|ask| ask()))
}

pub(crate) fn sign_in(
    variable: &str,
    token: Option<String>,
    wrangler: Option<Wrangler>,
) -> Result<SignedIn> {
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        let by = Signer::Token(variable.to_owned());
        return Ok(SignedIn { token, by });
    }
    let Some(Wrangler {
        mut command,
        within,
    }) = wrangler
    else {
        return Err(Error::invalid(format!(
            "the Cloudflare API token is not set. Set {variable} to a token for the account"
        )));
    };
    let none = |why: String| {
        Error::invalid(format!(
            "no Cloudflare sign-in: {variable} is not set, and {why}. Run `wrangler login` (Wrangler 4.152.0 or later), or set {variable} to an API token"
        ))
    };
    let output = (ask(&mut command, within))
        .map_err(|error| none(format!("Wrangler could not be started ({error})")))?;
    let Some(output) = output else {
        return Err(Error::invalid(format!(
            "no Cloudflare sign-in: {variable} is not set, and `wrangler auth token` gave no answer within {} seconds. Try again, or set {variable} to an API token",
            within.as_secs_f64()
        )));
    };
    if !output.status.success() {
        let why = format!("`wrangler auth token` gave no login ({})", output.status);
        return Err(none(why));
    }
    // `wrangler auth token --json` gives {"type": "oauth", "token": ...} for a login, or the API
    // key or token Wrangler holds, since 4.57.0; below the default WRANGLER_LOG, since 4.152.0.
    // https://developers.cloudflare.com/workers/wrangler/commands/general/
    // https://github.com/cloudflare/workers-sdk/releases/tag/wrangler@4.57.0
    // https://raw.githubusercontent.com/cloudflare/workers-sdk/refs/heads/main/packages/wrangler/CHANGELOG.md
    #[derive(Deserialize)]
    struct Given {
        r#type: String,
        token: Option<String>,
    }
    match serde_json::from_slice(&output.stdout) {
        _ if output.stdout.trim_ascii().is_empty() => Err(none(
            "`wrangler auth token --json` printed nothing, as Wrangler before 4.152.0 does"
                .to_owned(),
        )),
        Ok(Given { r#type, .. }) if r#type == "api_key" => Err(none(
            "Wrangler gives an API key and email, which Spelter cannot use".to_owned(),
        )),
        Ok(Given { r#type, .. }) if r#type == "api_token" => Err(none(
            "Wrangler gives an API token of its own, not a login".to_owned(),
        )),
        Ok(Given {
            r#type,
            token: Some(token),
        }) if r#type == "oauth" && !token.trim().is_empty() => {
            notice(format!(
                "Cloudflare: signed in with the Wrangler login, since {variable} is not set"
            ));
            Ok(SignedIn {
                token,
                by: Signer::Wrangler,
            })
        }
        _ => Err(none(
            "`wrangler auth token --json` printed no Wrangler login".to_owned(),
        )),
    }
}

fn ask(command: &mut Command, within: Duration) -> std::io::Result<Option<Output>> {
    let mut child = (command.stdout(Stdio::piped()).stderr(Stdio::null())).spawn()?;
    let started = Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() >= within {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().map(Some)
}

impl Signer {
    pub(crate) fn who(&self) -> String {
        match self {
            Signer::Token(variable) => format!("the API token in {variable}"),
            Signer::Wrangler => "the Wrangler login".to_owned(),
        }
    }
}

// A page of accounts holds at most 50.
// https://developers.cloudflare.com/api/resources/accounts/methods/list/
pub(crate) async fn only_account(api: &Api) -> Result<String> {
    #[derive(Deserialize)]
    struct Account {
        id: String,
        name: String,
    }
    let who = api.by.who();
    let set = "Set CLOUDFLARE_ACCOUNT_ID, or name one in the program with Cloudflare::default().account(id)";
    let request = api
        .request(Method::GET, "/accounts")
        .query(&[("per_page", "50")]);
    let (accounts, info): (Vec<Account>, Value) = (api.send_listing(request).await).map_err(|error| {
        Error::invalid(format!(
            "the Cloudflare account is not set, and the accounts {who} reaches could not be listed ({error}). {set}"
        ))
    })?;
    let total = info["total_count"]
        .as_u64()
        .unwrap_or(accounts.len() as u64);
    match accounts.as_slice() {
        [] => Err(Error::invalid(format!(
            "{who} lists no Cloudflare account. {set}"
        ))),
        [account] if total == 1 => {
            super::validate_id(&account.id)?;
            notice(format!(
                "Cloudflare: using the account {} ({}), the only one {who} reaches",
                account.name, account.id
            ));
            Ok(account.id.clone())
        }
        _ => {
            let listed: Vec<String> = (accounts.iter())
                .map(|account| format!("{} ({})", account.name, account.id))
                .collect();
            let more = match total.saturating_sub(accounts.len() as u64) {
                0 => String::new(),
                more => format!(", and {more} more"),
            };
            Err(Error::invalid(format!(
                "{who} reaches {total} Cloudflare accounts: {}{more}. Choose one with CLOUDFLARE_ACCOUNT_ID, or name it in the program with Cloudflare::default().account(id)",
                listed.join(", ")
            )))
        }
    }
}

pub(crate) fn wrangler() -> Wrangler {
    let mut command = Command::new("wrangler");
    spelter::tool_environment(&mut command);
    spelter::login_environment(&mut command);
    for proxy in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        if let Some(value) = std::env::var_os(proxy) {
            command.env(proxy, value);
        }
    }
    command
        .args(["auth", "token", "--json"])
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_LOG", "error")
        .stdin(Stdio::null());
    Wrangler {
        command,
        within: Duration::from_secs(30),
    }
}

fn notice(line: String) {
    static SAID: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    if SAID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(line.clone())
    {
        eprintln!("{line}");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use spelter::ErrorKind;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    const TOKEN: &str = "CLOUDFLARE_API_TOKEN";

    fn stand_in(dir: &Path, reply: &str, code: i32) -> Wrangler {
        script(dir, &format!("printf '%s' '{reply}'\nexit {code}"))
    }

    fn script(dir: &Path, then: &str) -> Wrangler {
        let script = dir.join("wrangler");
        let runs = dir.join("runs");
        let body = format!("#!/bin/sh\necho \"$@\" >> '{}'\n{then}\n", runs.display());
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut asked = wrangler();
        asked.command.env("PATH", dir);
        asked
    }

    fn runs(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("runs")).unwrap_or_default()
    }

    fn refused(given: Result<SignedIn>) -> String {
        let Err(error) = given else {
            panic!("signed in");
        };
        assert_eq!(error.kind(), ErrorKind::Invalid);
        error.to_string()
    }

    #[test]
    fn a_token_in_the_environment_wins_and_wrangler_is_not_asked() {
        let dir = tempfile::tempdir().unwrap();
        let login = r#"{"type":"oauth","token":"from-wrangler"}"#;
        let signed = sign_in(
            TOKEN,
            Some("from-env".into()),
            Some(stand_in(dir.path(), login, 0)),
        );
        let signed = signed.unwrap();
        assert_eq!(
            (signed.token.as_str(), signed.by),
            ("from-env", Signer::Token(TOKEN.into()))
        );
        assert_eq!(runs(dir.path()), "");
        let named = sign_in("SITE_TOKEN", None, None);
        assert_eq!(
            refused(named),
            "the Cloudflare API token is not set. Set SITE_TOKEN to a token for the account"
        );
    }

    #[test]
    fn without_a_token_the_wrangler_login_signs_in() {
        let dir = tempfile::tempdir().unwrap();
        let login = r#"{"type":"oauth","token":"from-wrangler"}"#;
        let signed = sign_in(
            TOKEN,
            Some("  ".into()),
            Some(stand_in(dir.path(), login, 0)),
        );
        let signed = signed.unwrap();
        assert_eq!(
            (signed.token.as_str(), signed.by),
            ("from-wrangler", Signer::Wrangler)
        );
        assert_eq!(runs(dir.path()), "auth token --json\n");
    }

    #[test]
    fn no_login_no_answer_and_no_wrangler_each_say_both_ways_in() {
        let ways = "Run `wrangler login` (Wrangler 4.152.0 or later), or set CLOUDFLARE_API_TOKEN to an API token";
        let dir = tempfile::tempdir().unwrap();
        let failed = sign_in(TOKEN, None, Some(stand_in(dir.path(), "", 1)));
        assert_eq!(
            refused(failed),
            format!(
                "no Cloudflare sign-in: CLOUDFLARE_API_TOKEN is not set, and `wrangler auth token` gave no login (exit status: 1). {ways}"
            )
        );
        let answers = [
            (
                "Not JSON",
                "`wrangler auth token --json` printed no Wrangler login",
            ),
            (
                r#"{"type":"oauth","token":""}"#,
                "`wrangler auth token --json` printed no Wrangler login",
            ),
            (
                "",
                "`wrangler auth token --json` printed nothing, as Wrangler before 4.152.0 does",
            ),
            (
                r#"{"type":"api_key","key":"k","email":"e"}"#,
                "Wrangler gives an API key and email, which Spelter cannot use",
            ),
            (
                r#"{"type":"api_token","token":"t"}"#,
                "Wrangler gives an API token of its own, not a login",
            ),
        ];
        for (answer, why) in answers {
            let given = sign_in(TOKEN, None, Some(stand_in(dir.path(), answer, 0)));
            assert_eq!(
                refused(given),
                format!(
                    "no Cloudflare sign-in: CLOUDFLARE_API_TOKEN is not set, and {why}. {ways}"
                )
            );
        }
        let empty = tempfile::tempdir().unwrap();
        let mut missing = wrangler();
        missing.command.env("PATH", empty.path());
        let missing = refused(sign_in(TOKEN, None, Some(missing)));
        assert!(
            missing.starts_with("no Cloudflare sign-in: CLOUDFLARE_API_TOKEN is not set, and Wrangler could not be started (")
                && missing.ends_with(&format!("). {ways}")),
            "{missing}"
        );
    }

    #[test]
    fn a_wrangler_that_does_not_answer_is_given_up_on_and_says_how_to_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let login = r#"{"type":"oauth","token":"late"}"#;
        let mut stalled = script(
            dir.path(),
            &format!("/usr/bin/sleep 5\nprintf '%s' '{login}'"),
        );
        stalled.within = std::time::Duration::from_millis(500);
        let started = std::time::Instant::now();
        let given = sign_in(TOKEN, None, Some(stalled));
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert_eq!(
            refused(given),
            "no Cloudflare sign-in: CLOUDFLARE_API_TOKEN is not set, and `wrangler auth token` gave no answer within 0.5 seconds. Try again, or set CLOUDFLARE_API_TOKEN to an API token"
        );
    }

    #[test]
    fn wrangler_is_given_only_what_it_needs() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("seen");
        let login = r#"{"type":"oauth","token":"t"}"#;
        let asked = script(
            dir.path(),
            &format!("/usr/bin/env > '{}'\nprintf '%s' '{login}'", seen.display()),
        );
        sign_in(TOKEN, None, Some(asked)).unwrap();
        let seen = std::fs::read_to_string(seen).unwrap();
        let names: Vec<&str> = seen
            .lines()
            .filter_map(|line| line.split('=').next())
            .collect();
        assert!(
            names.contains(&"PATH") && seen.contains("\nWRANGLER_LOG=error\n"),
            "{seen}"
        );
        assert!(seen.contains("WRANGLER_SEND_METRICS=false"), "{seen}");
        for inherited in [
            "CARGO_MANIFEST_DIR",
            "CARGO_PKG_NAME",
            "CLOUDFLARE_API_TOKEN",
        ] {
            assert!(
                !names.contains(&inherited),
                "{inherited} reached wrangler: {seen}"
            );
        }
    }

    #[test]
    fn a_named_token_never_asks_wrangler_and_the_default_does() {
        let dir = tempfile::tempdir().unwrap();
        let login = r#"{"type":"oauth","token":"from-wrangler"}"#;
        let named = sign_in_as(
            Some("SITE_TOKEN"),
            None,
            Some(|| stand_in(dir.path(), login, 0)),
        );
        assert_eq!(
            refused(named),
            "the Cloudflare API token is not set. Set SITE_TOKEN to a token for the account"
        );
        assert_eq!(runs(dir.path()), "");
        let default = sign_in_as(None, None, Some(|| stand_in(dir.path(), login, 0)));
        assert_eq!(default.unwrap().by, Signer::Wrangler);
        assert_eq!(runs(dir.path()), "auth token --json\n");
    }
}
