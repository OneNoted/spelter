use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use spelter_core::{Error, Result};

use crate::value::Secret;

/// A secret named in the program and read at deploy time. Declare one with
/// [`secret!`](crate::secret).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a declared secret",
    label = "not declared with `spelter::secret!`",
    note = "declare it once, as `spelter::secret! {{ pub {Self} = \"NAME_IN_THE_DEPLOYER_ENVIRONMENT\"; }}`, and read it through a `spelter::SecretValue<{Self}>` field"
)]
pub trait SecretSource: 'static {
    /// An environment variable, or a key in `.env`.
    const NAME: &'static str;

    /// Public guidance if reading fails. Set it for a custom reader. The
    /// reader's own error is never shown.
    const HELP: Option<&'static str> = None;

    /// Spelter reads it while planning and again before applying. Return the
    /// same value until it rotates.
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

/// Secrets a provider computes from what follows `prefix` in their name, which
/// is public. A name can come from a document of someone else's, so `read`
/// decides what it may look at, and its error is shown.
#[doc(hidden)]
#[cfg(not(spelter_function))]
pub struct Computed {
    pub prefix: &'static str,
    pub read: fn(&str) -> Result<Secret<String>>,
}

#[cfg(not(spelter_function))]
inventory::collect!(Computed);

/// Reads `name` if a linked provider computes it.
#[cfg(not(spelter_function))]
pub(crate) fn computed(name: &str) -> Option<impl Fn() -> Result<Secret<String>>> {
    let mut all = inventory::iter::<Computed>.into_iter();
    let (computed, of) = all.find_map(|one| Some((one, name.strip_prefix(one.prefix)?)))?;
    let of = of.to_owned();
    Some(move || (computed.read)(&of))
}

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
            None => value.split(" #").next().unwrap_or(value).trim_end(),
        };
        if !name.is_empty() {
            values.insert(name.to_string(), value.to_string());
        }
    }
    values
}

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

/// From the process environment, else from `.env` in the working directory.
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
