use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use serde::Deserialize;
use spelter::{Error, Result};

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

pub(crate) fn sign_in(
    variable: &str,
    token: Option<String>,
    wrangler: Option<Command>,
) -> Result<SignedIn> {
    if let Some(token) = token.filter(|token| !token.trim().is_empty()) {
        let by = Signer::Token(variable.to_owned());
        return Ok(SignedIn { token, by });
    }
    let Some(mut wrangler) = wrangler else {
        return Err(Error::invalid(format!(
            "the Cloudflare API token is not set. Set {variable} to a token for the account"
        )));
    };
    let none = |why: String| {
        Error::invalid(format!(
            "no Cloudflare sign-in: {variable} is not set, and {why}. Run `wrangler login` (Wrangler 4.57.0 or later), or set {variable} to an API token"
        ))
    };
    let output = (wrangler.output())
        .map_err(|error| none(format!("Wrangler could not be started ({error})")))?;
    if !output.status.success() {
        let why = format!("`wrangler auth token` gave no login ({})", output.status);
        return Err(none(why));
    }
    // `wrangler auth token --json` gives {"type": "oauth", "token": ...} for a login, since Wrangler 4.57.0.
    // https://developers.cloudflare.com/workers/wrangler/commands/general/
    // https://github.com/cloudflare/workers-sdk/releases/tag/wrangler@4.57.0
    #[derive(Deserialize)]
    struct Given {
        r#type: String,
        token: Option<String>,
    }
    match serde_json::from_slice(&output.stdout) {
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

// Wrangler logs at the level WRANGLER_LOG names, "log" by default.
// https://developers.cloudflare.com/workers/wrangler/system-environment-variables/
pub(crate) fn wrangler() -> Command {
    let mut command = Command::new("wrangler");
    command
        .args(["auth", "token", "--json"])
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_LOG", "log")
        .stdin(Stdio::null());
    command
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

    fn stand_in(dir: &Path, reply: &str, code: i32) -> Command {
        let script = dir.join("wrangler");
        let runs = dir.join("runs");
        let body = format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\nprintf '%s' '{reply}'\nexit {code}\n",
            runs.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = wrangler();
        command.env("PATH", dir);
        command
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
        let ways = "Run `wrangler login` (Wrangler 4.57.0 or later), or set CLOUDFLARE_API_TOKEN to an API token";
        let dir = tempfile::tempdir().unwrap();
        let failed = sign_in(TOKEN, None, Some(stand_in(dir.path(), "", 1)));
        assert_eq!(
            refused(failed),
            format!(
                "no Cloudflare sign-in: CLOUDFLARE_API_TOKEN is not set, and `wrangler auth token` gave no login (exit status: 1). {ways}"
            )
        );
        for unexpected in [
            "Not JSON",
            r#"{"type":"api_key","key":"k","email":"e"}"#,
            r#"{"type":"oauth","token":""}"#,
        ] {
            let given = sign_in(TOKEN, None, Some(stand_in(dir.path(), unexpected, 0)));
            assert_eq!(
                refused(given),
                format!(
                    "no Cloudflare sign-in: CLOUDFLARE_API_TOKEN is not set, and `wrangler auth token --json` printed no Wrangler login. {ways}"
                )
            );
        }
        let empty = tempfile::tempdir().unwrap();
        let mut missing = wrangler();
        missing.env("PATH", empty.path());
        let missing = refused(sign_in(TOKEN, None, Some(missing)));
        assert!(
            missing.starts_with("no Cloudflare sign-in: CLOUDFLARE_API_TOKEN is not set, and Wrangler could not be started (")
                && missing.ends_with(&format!("). {ways}")),
            "{missing}"
        );
    }
}
