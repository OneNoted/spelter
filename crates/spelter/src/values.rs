//! Values a program declares once and every host delivers: plain
//! variables and secrets.
//!
//! A variable is declared with [`vars!`](crate::vars!) and read through a
//! [`Var<V>`] field. A secret is declared with
//! [`secret!`](crate::secret!) and read through a [`SecretValue<S>`] field.
//! Both are fields of the struct a handler is given, on every host:
//!
//! ```
//! use spelter::prelude::*;
//!
//! vars! {
//!     /// The longest note, in bytes.
//!     pub MaxNoteBytes: usize = 4096;
//!     /// The site's title, per stage.
//!     pub Title: String = |stack| format!("Notes ({})", stack.stage);
//! }
//!
//! spelter::secret! {
//!     /// Whoever sends this token may write notes.
//!     pub WriteToken = "NOTES_WRITE_TOKEN";
//! }
//!
//! # struct Site;
//! # impl spelter::Host for Site { type Allow = String; type Env = (); }
//! # impl<V: spelter::Variable> spelter::Bindings<Site> for Var<V> {
//! #     type Wiring = String;
//! #     fn grant(_: &Scope) -> Result<spelter::Grant<Site, String>> { Ok(spelter::Grant::new("Var", Var::<V>::name())) }
//! #     async fn connect(_: String, _: &()) -> Result<Self> { unimplemented!() }
//! # }
//! # impl<S: spelter::SecretSource> spelter::Bindings<Site> for SecretValue<S> {
//! #     type Wiring = String;
//! #     fn grant(_: &Scope) -> Result<spelter::Grant<Site, String>> { Ok(spelter::Grant::new("Secret", SecretValue::<S>::name())) }
//! #     async fn connect(_: String, _: &()) -> Result<Self> { unimplemented!() }
//! # }
//! #[derive(Bindings)]
//! pub struct ApiDeps {
//!     max_note_bytes: Var<MaxNoteBytes>,
//!     title: Var<Title>,
//!     token: SecretValue<WriteToken>,
//! }
//!
//! fn too_long(deps: &ApiDeps, note: &str) -> bool {
//!     note.len() > *deps.max_note_bytes
//! }
//!
//! // In a test, each is built from its value.
//! let deps = ApiDeps {
//!     max_note_bytes: Var::new(4),
//!     title: Var::new("Notes (test)".to_string()),
//!     token: SecretValue::new("test-token"),
//! };
//! assert!(too_long(&deps, "milk and eggs"));
//! assert_eq!(deps.token.expose(), "test-token");
//! ```
//!
//! Each host's provider delivers them in its own way, by the name
//! [`host_name`] derives from the declaration: `MaxNoteBytes` is
//! `MAX_NOTE_BYTES`. A Lambda function gets a variable as an environment
//! variable of that name and a secret from an encrypted parameter; a Worker
//! gets a plain text binding and a secret binding of that name.
//!
//! A variable is public: anyone who can read the host's settings can read
//! it, and a plan shows its value. A secret's value is read from the
//! deployer when the stack is deployed and never appears in a plan or in
//! state.

use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::str::FromStr;

use spelter_core::{Error, Result};

use crate::resource::StackInfo;
use crate::secret::SecretSource;
use crate::value::Secret;

/// A declared variable: its name and its value for a stack. Declare one
/// with [`vars!`](crate::vars!).
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a declared variable",
    label = "not declared with `spelter::vars!`",
    note = "declare it once, as `spelter::vars! {{ pub {Self}: TYPE = VALUE; }}`, and read it through a `spelter::Var<{Self}>` field"
)]
pub trait Variable: 'static {
    /// The name the program gave it, such as `ShowDates`. Every host names
    /// it after this; see [`host_name`].
    const NAME: &'static str;
    /// The Rust type of its value, as written, such as `bool`.
    const KIND: &'static str;
    /// The value's type. A host carries it as text, written with `Display`
    /// and read back with `FromStr`.
    type Value: fmt::Display + FromStr + 'static;

    /// The value for this stack and stage.
    fn value(stack: &StackInfo) -> Self::Value;
}

/// Declare variables as types. Each line is `NAME: TYPE = VALUE;`, or
/// `NAME: TYPE = |stack| VALUE;` to vary it by stack and stage. The value
/// must be the same wherever the program runs: compute it from the stack,
/// never from the environment or a file.
///
/// ```
/// spelter::vars! {
///     /// Whether pages show their dates.
///     pub ShowDates: bool = true;
///     /// The site's title, per stage.
///     pub Title: String = |stack| format!("Notes ({})", stack.stage);
/// }
/// ```
#[macro_export]
macro_rules! vars {
    () => {};
    ($(#[$meta:meta])* $vis:vis $name:ident : $ty:ty = |$stack:ident| $value:expr ; $($rest:tt)*) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default)]
        $vis struct $name;

        impl $crate::Variable for $name {
            const NAME: &'static str = ::core::stringify!($name);
            const KIND: &'static str = ::core::stringify!($ty);
            type Value = $ty;

            #[allow(unused_variables)]
            fn value($stack: &$crate::StackInfo) -> $ty {
                $crate::__VarValue::<$ty>::__into($value)
            }
        }

        $crate::vars! { $($rest)* }
    };
    ($(#[$meta:meta])* $vis:vis $name:ident : $ty:ty = $value:expr ; $($rest:tt)*) => {
        $crate::vars! {
            $(#[$meta])* $vis $name : $ty = |_stack| $value ;
            $($rest)*
        }
    };
}

/// What a value in [`vars!`](crate::vars!) may be written as: the
/// variable's type, or text for a `String`. An integer literal takes the
/// variable's type, which `Into` would not let it.
#[doc(hidden)]
pub trait __VarValue<T> {
    fn __into(self) -> T;
}

impl<T> __VarValue<T> for T {
    fn __into(self) -> T {
        self
    }
}

impl __VarValue<String> for &str {
    fn __into(self) -> String {
        self.to_owned()
    }
}

/// The value of the variable `V`, as the host delivered it. It
/// dereferences to the value.
///
/// Every host that runs code implements `Bindings` for it in its own
/// crate. In a native test, build one with [`Var::new`].
pub struct Var<V: Variable> {
    value: V::Value,
    variable: PhantomData<fn() -> V>,
}

impl<V: Variable> Var<V> {
    /// A variable with this value, to build what a handler is given in a
    /// test.
    pub fn new(value: V::Value) -> Self {
        Var {
            value,
            variable: PhantomData,
        }
    }

    /// The name every host gives the variable: its declared name in
    /// capitals, words split by underscores. `ShowDates` is `SHOW_DATES`.
    pub fn name() -> String {
        host_name(V::NAME)
    }

    /// The value for this stack, as the text a host carries.
    ///
    /// The running code reads that text back with `FromStr`, so a value
    /// whose text its type cannot read back, or reads back as another
    /// value, is refused here, when the program runs at the deployer,
    /// rather than at the function's start. Whether the value read back is
    /// the same is judged by its text: written again, it must be the text
    /// the host carries.
    pub fn text(stack: &StackInfo) -> Result<String> {
        let text = V::value(stack).to_string();
        let refused = |why: &str| {
            Error::invalid(format!(
                "the variable {} is {text:?} for this stage, and {why}; a host carries it as that text, and the running code reads it back as a {}",
                V::NAME,
                V::KIND
            ))
        };
        match text.parse::<V::Value>() {
            Ok(back) if back.to_string() == text => Ok(text),
            Ok(back) => Err(refused(&format!("it reads back as {:?}", back.to_string()))),
            Err(_) => Err(refused(&format!(
                "a {} cannot read that text back",
                V::KIND
            ))),
        }
    }

    /// Read the value back from the text a host delivered.
    pub fn parse(text: &str) -> Result<Self> {
        text.parse().map(Var::new).map_err(|_| {
            Error::invalid(format!(
                "the variable {} is not a {}",
                Self::name(),
                V::KIND
            ))
        })
    }

    /// The value, by ownership.
    pub fn into_inner(self) -> V::Value {
        self.value
    }
}

impl<V: Variable> Deref for Var<V> {
    type Target = V::Value;

    fn deref(&self) -> &V::Value {
        &self.value
    }
}

impl<V: Variable> Clone for Var<V>
where
    V::Value: Clone,
{
    fn clone(&self) -> Self {
        Var::new(self.value.clone())
    }
}

impl<V: Variable> fmt::Debug for Var<V>
where
    V::Value: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Var<{}>({:?})", V::NAME, self.value)
    }
}

/// The value of the secret `S`, as the host delivered it. It dereferences
/// to a [`Secret`], which does not print.
///
/// `S` is declared with [`secret!`](crate::secret!). Its value is read
/// from the deployer when the stack is deployed, and a deploy fails before
/// it changes anything if the value is missing. Every host that runs code
/// implements `Bindings` for it in its own crate and keeps the value out of
/// plans, state and the host's public settings. In a native test, build
/// one with [`SecretValue::new`].
pub struct SecretValue<S: SecretSource> {
    value: Secret<String>,
    source: PhantomData<fn() -> S>,
}

impl<S: SecretSource> SecretValue<S> {
    /// A secret with this value, to build what a handler is given in a
    /// test.
    pub fn new(value: impl Into<String>) -> Self {
        Self::from_secret(Secret::new(value.into()))
    }

    /// The secret a host delivered.
    pub fn from_secret(value: Secret<String>) -> Self {
        SecretValue {
            value,
            source: PhantomData,
        }
    }
}

impl<S: SecretSource> SecretValue<S> {
    /// The name every host gives the secret: the name of its declared type
    /// in capitals, words split by underscores. `WriteToken` is
    /// `WRITE_TOKEN`, whatever the deployer's environment calls it.
    pub fn name() -> String {
        host_name(type_name::<S>())
    }
}

impl<S: SecretSource> Deref for SecretValue<S> {
    type Target = Secret<String>;

    fn deref(&self) -> &Secret<String> {
        &self.value
    }
}

impl<S: SecretSource> Clone for SecretValue<S> {
    fn clone(&self) -> Self {
        Self::from_secret(self.value.clone())
    }
}

impl<S: SecretSource> fmt::Debug for SecretValue<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue(<redacted>)")
    }
}

/// The last segment of a type's path, without its parameters: `WriteToken`
/// for `notes::WriteToken`.
fn type_name<T>() -> &'static str {
    let full = std::any::type_name::<T>();
    let base = full.split('<').next().unwrap_or(full);
    base.rsplit("::").next().unwrap_or(base)
}

/// The name a host gives something the program declared: a Worker binding,
/// an environment variable, a key. The declared name in capitals, words
/// split by underscores: `ReceiptsArchive` is `RECEIPTS_ARCHIVE` and
/// `HTTPCache` is `HTTP_CACHE`.
///
/// The deployer and the running code both find a value by this rule, so
/// they always agree on its name.
pub fn host_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut previous: Option<char> = None;
    let chars: Vec<char> = name.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
            previous = Some(c);
            continue;
        }
        let next_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
        let boundary = c.is_ascii_uppercase()
            && previous.is_some_and(|p| {
                p.is_ascii_lowercase()
                    || p.is_ascii_digit()
                    || (p.is_ascii_uppercase() && next_lower)
            });
        if boundary && !out.ends_with('_') {
            out.push('_');
        }
        out.push(c.to_ascii_uppercase());
        previous = Some(c);
    }
    out.trim_matches('_').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_declaration() {
        for (name, expected) in [
            ("Notes", "NOTES"),
            ("ReceiptsArchive", "RECEIPTS_ARCHIVE"),
            ("HTTPCache", "HTTP_CACHE"),
            ("Ai", "AI"),
            ("Queue2Jobs", "QUEUE2_JOBS"),
            ("already_snake", "ALREADY_SNAKE"),
        ] {
            assert_eq!(host_name(name), expected);
        }
    }

    crate::vars! {
        Limit: u32 = 3;
        Size: usize = 4096;
        Greeting: String = "hello";
        Title: String = |stack| format!("{} {}", stack.name, stack.stage);
    }

    crate::secret! {
        WriteToken = "SOME_OTHER_NAME";
    }

    #[test]
    fn a_variable_is_named_and_carried_as_text() {
        let stack = StackInfo {
            name: "notes".into(),
            stage: "prod".into(),
        };
        assert_eq!(Var::<Limit>::name(), "LIMIT");
        assert_eq!(Var::<Size>::text(&stack).unwrap(), "4096");
        assert_eq!(Var::<Greeting>::text(&stack).unwrap(), "hello");
        assert_eq!(Var::<Title>::text(&stack).unwrap(), "notes prod");
        assert_eq!(*Var::<Limit>::parse("7").unwrap(), 7);
        assert_eq!(
            Var::<Limit>::parse("seven").unwrap_err().to_string(),
            "the variable LIMIT is not a u32"
        );
    }

    #[test]
    fn a_secret_is_named_after_its_type_and_does_not_print() {
        assert_eq!(SecretValue::<WriteToken>::name(), "WRITE_TOKEN");
        let secret = SecretValue::<WriteToken>::new("hunter2");
        assert_eq!(format!("{secret:?}"), "SecretValue(<redacted>)");
        assert_eq!(secret.expose(), "hunter2");
    }
}
