//! Where secrets come from.
//!
//! A named source keeps secret material out of the declaration. By default
//! the engine checks the process environment first, then the selected
//! environment file. A custom [`SecretSource`] can read another store.
//!
//! ```
//! spelter::secret! {
//!     /// The Stripe API key.
//!     pub StripeKey = "STRIPE_API_KEY";
//! }
//! ```
//!
//! A function asks for it through a [`SecretValue<StripeKey>`](crate::SecretValue)
//! field, on every host, and a resource takes it as a prop:
//! `.token(StripeKey)`. The deploy fails before anything is changed if the
//! value is not there, and names every secret that is missing.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use spelter_core::{Error, Result};

use crate::value::Secret;

/// A secret named in the program and read at deploy time.
///
/// Declare one with [`secret!`](crate::secret).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a declared secret",
    label = "not declared with `spelter::secret!`",
    note = "declare it once, as `spelter::secret! {{ pub {Self} = \"NAME_IN_THE_DEPLOYER_ENVIRONMENT\"; }}`, and read it through a `spelter::SecretValue<{Self}>` field"
)]
pub trait SecretSource: 'static {
    /// The name the value is looked up by: an environment variable, or a
    /// key in `.env`.
    const NAME: &'static str;

    /// Public guidance if reading fails. Set this for a custom reader.
    /// The default explains how to set an environment secret. The engine
    /// never displays the original reader error.
    const HELP: Option<&'static str> = None;

    /// Read the current value. Spelter fingerprints it during planning and
    /// reads again before applying. Return a stable value until it rotates.
    fn read() -> Result<Secret<String>> {
        lookup(Self::NAME)
    }
}

/// Name secrets as types.
///
/// Each entry defines a unit struct that implements [`SecretSource`].
///
/// ```
/// spelter::secret! {
///     /// The Stripe API key.
///     pub StripeKey = "STRIPE_API_KEY";
/// }
/// ```
#[macro_export]
macro_rules! secret {
    ($($(#[$meta:meta])* $vis:vis $name:ident = $key:literal ;)*) => {
        $(
            $(#[$meta])*
            #[derive(Clone, Copy, Debug, Default)]
            $vis struct $name;

            impl $crate::SecretSource for $name {
                const NAME: &'static str = $key;
            }
        )*
    };
}

/// Parse the contents of a `.env` file: `NAME=value` lines, with optional
/// `export`, `#` comments, and single or double quotes around the value.
fn parse_dotenv(contents: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for line in contents.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        let quoted = |quote: char| {
            value
                .strip_prefix(quote)
                .and_then(|rest| rest.strip_suffix(quote))
        };
        let value = match quoted('"').or_else(|| quoted('\'')) {
            Some(inner) => inner,
            // An unquoted value ends at a comment.
            None => value.split(" #").next().unwrap_or(value).trim_end(),
        };
        if !name.is_empty() {
            values.insert(name.to_string(), value.to_string());
        }
    }
    values
}

// Keep only the selected path. In particular a long-running process must
// not keep every credential from .env, or miss rotation after approval.
static DOTENV: OnceLock<std::path::PathBuf> = OnceLock::new();

#[cfg(not(spelter_function))]
pub(crate) fn set_file(path: &Path) -> Result<()> {
    std::fs::read_to_string(path)
        .map_err(|e| Error::invalid(format!("cannot read {}: {e}", path.display())))?;
    DOTENV
        .set(path.to_owned())
        .map_err(|_| Error::invalid("the environment file was already selected"))
}

pub(crate) fn configured(name: &str) -> Option<String> {
    std::env::var(name).ok().or_else(|| {
        let contents = std::fs::read_to_string(dotenv()).ok()?;
        parse_dotenv(&contents).remove(name)
    })
}

fn dotenv() -> &'static Path {
    DOTENV
        .get()
        .map_or_else(|| Path::new(".env"), |p| p.as_path())
}

#[cfg(not(spelter_function))]
pub(crate) fn passphrase(name: String) -> crate::LocalKey {
    crate::LocalKey::named_passphrase(name, configured, help)
}

pub(crate) fn help() -> String {
    format!("Export it or add it to {}", dotenv().display())
}

/// Read the secret called `name`: from the process environment, else from
/// `.env` in the working directory.
pub fn lookup(name: &str) -> Result<Secret<String>> {
    configured(name)
        .map(Secret::new)
        .ok_or_else(|| Error::invalid(format!("the secret {name} is not set. {}", help())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_lines_are_read_the_usual_way() {
        let values = parse_dotenv(
            "# keys\nPLAIN=one\nexport EXPORTED=two\nQUOTED=\"three = 3 # not a comment\"\nSINGLE='four'\nTRAILING=five # a comment\nEMPTY=\n\nnot a line\n",
        );
        assert_eq!(values["PLAIN"], "one");
        assert_eq!(values["EXPORTED"], "two");
        assert_eq!(values["QUOTED"], "three = 3 # not a comment");
        assert_eq!(values["SINGLE"], "four");
        assert_eq!(values["TRAILING"], "five");
        assert_eq!(values["EMPTY"], "");
        assert_eq!(values.len(), 6);
    }

    #[test]
    fn a_missing_secret_says_where_to_put_it() {
        let error = lookup("SPELTER_TEST_SECRET_THAT_IS_NOT_SET").unwrap_err();
        assert_eq!(
            error.to_string(),
            "the secret SPELTER_TEST_SECRET_THAT_IS_NOT_SET is not set. Export it or add it to .env"
        );
    }
}
