//! Plain variables: public text a Worker reads from its environment.
//!
//! ```
//! use spelter::prelude::*;
//! use spelter_cloudflare::vars;
//!
//! vars! {
//!     /// Whether pages show their dates.
//!     pub ShowDates: bool = true;
//!     /// The site's title, per stage.
//!     pub Title: String = |stack| format!("Notes ({})", stack.stage);
//! }
//!
//! #[derive(Bindings)]
//! pub struct Site {
//!     show_dates: vars::Var<ShowDates>,
//!     title: vars::Var<Title>,
//! }
//!
//! fn heading(site: &Site) -> String {
//!     if *site.show_dates { format!("{} · today", *site.title) } else { site.title.to_string() }
//! }
//! ```
//!
//! A variable is public: anyone who can read the Worker's settings can
//! read it, and the plan shows its value. Keep secrets in a
//! [Secrets Store secret](crate::secrets).

use std::fmt::Display;
use std::marker::PhantomData;
use std::ops::Deref;
use std::str::FromStr;

use spelter::{BindingContract, Bindings, Grant, Input, Scope, StackInfo};

use crate::binding::{Allow, binding_name};
use crate::worker::{Env, Worker};

/// A declared variable: its name and its value for a stack. Declare one
/// with [`vars!`](crate::vars!).
pub trait Variable: 'static {
    /// The name the program gave it, which names its binding: `ShowDates`
    /// is `SHOW_DATES`.
    const NAME: &'static str;
    /// The Rust type of its value, as written, such as `bool`.
    const KIND: &'static str;
    /// The value's type. It is written as text and parsed back.
    type Value: Display + FromStr + 'static;

    /// The value for this stack and stage.
    fn value(stack: &StackInfo) -> Self::Value;
}

/// Declare variables as types. Each line is `NAME: TYPE = VALUE;`, or
/// `NAME: TYPE = |stack| VALUE;` to vary it by stack and stage.
#[macro_export]
macro_rules! vars {
    () => {};
    ($(#[$meta:meta])* $vis:vis $name:ident : $ty:ty = |$stack:ident| $value:expr ; $($rest:tt)*) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default)]
        $vis struct $name;

        impl $crate::vars::Variable for $name {
            const NAME: &'static str = ::core::stringify!($name);
            const KIND: &'static str = ::core::stringify!($ty);
            type Value = $ty;

            #[allow(unused_variables, clippy::useless_conversion)]
            fn value($stack: &::spelter::StackInfo) -> $ty {
                ::core::convert::Into::into($value)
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

/// The value of the variable `V`, read from the Worker's environment.
/// It dereferences to the value.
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
}

impl<V: Variable> Deref for Var<V> {
    type Target = V::Value;

    fn deref(&self) -> &V::Value {
        &self.value
    }
}

impl<V: Variable> Bindings<Worker> for Var<V> {
    const CONTRACT: BindingContract = BindingContract::Label(V::KIND);
    type Wiring = String;

    fn grant(cx: &Scope) -> spelter::Result<Grant<Worker, String>> {
        let name = binding_name(V::NAME);
        let text = V::value(cx.info()).to_string();
        Ok(
            Grant::new("Cloudflare.Var", name.clone()).allow(Allow::binding(
                &name,
                "plain_text",
                [("text", Input::from(text).erase())],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let text = env
            .var(&name)
            .map_err(|error| {
                spelter::Error::invalid(format!("the variable {name} is missing: {error}"))
            })?
            .to_string();
        let value = text.parse().map_err(|_| {
            spelter::Error::invalid(format!("the variable {name} is not a {}", V::KIND))
        })?;
        Ok(Var::new(value))
    }
}
