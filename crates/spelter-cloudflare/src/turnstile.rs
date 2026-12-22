//! Turnstile, Cloudflare's [CAPTCHA alternative](https://developers.cloudflare.com/turnstile/).
//! A widget is what a page embeds by its sitekey and what a server checks a
//! visitor's token against with its secret.
//!
//! ```
//! use spelter_cloudflare::turnstile::{Mode, Widget};
//!
//! spelter::declare! {
//!     pub Signup: Widget = Widget::new("Signup", vec!["app.example.com".to_owned()], Mode::Managed);
//! }
//! ```
//!
//! The secret comes from Cloudflare when the widget is made and is kept as
//! private state: never in a plan. In local development the widget is
//! Cloudflare's [test widget that always passes](https://developers.cloudflare.com/turnstile/troubleshooting/testing/), which works on `localhost`.

use serde::{Deserialize, Serialize};
use spelter::Secret;

/// How a widget asks a visitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    NonInteractive,
    Invisible,
    Managed,
}

/// The clearance a passed challenge grants on the account's own sites.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clearance {
    NoClearance,
    Jschallenge,
    Managed,
    Interactive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Region {
    World,
    China,
}

#[spelter::attrs]
pub struct WidgetAttrs {
    /// What a page embeds.
    pub sitekey: String,
    pub name: String,
    pub domains: Vec<String>,
    pub mode: Mode,
    pub clearance_level: Option<Clearance>,
    pub region: Option<Region>,
    /// `None` in local development.
    pub account_id: Option<String>,
    /// What a server sends to [siteverify](https://developers.cloudflare.com/turnstile/get-started/server-side-validation/).
    pub secret: Secret<String>,
}

/// A Turnstile widget.
#[spelter::resource("Cloudflare.Turnstile.Widget", attrs = WidgetAttrs, provider = crate::Cloudflare)]
pub struct Widget {
    /// The hostnames a page that embeds it may be served from, at most ten.
    /// They need not be on the account.
    #[prop(required)]
    pub domains: Vec<String>,
    #[prop(required)]
    pub mode: Mode,
    /// Generated from the stack, stage and ID if omitted. Cloudflare lets
    /// two widgets share a name.
    pub name: Option<String>,
    pub clearance_level: Option<Clearance>,
    /// Changing it replaces the widget.
    #[prop(immutable)]
    pub region: Option<Region>,
}

#[cfg(not(spelter_function))]
impl crate::remote::plain::Plain for Widget {
    const KIND: &'static str = "turnstile";
    const PATH: &'static str = "challenges/widgets";
    const ID: &'static str = "sitekey";
    const LONGEST: usize = 254;
    const PUT: bool = true;
    const ONE_ONLY: &'static [&'static str] = &["secret"];

    fn named(props: &WidgetProps) -> Option<&str> {
        props.name.as_deref()
    }

    fn body(props: &WidgetProps) -> serde_json::Value {
        serde_json::json!({
            "domains": props.domains,
            "mode": props.mode,
            "clearance_level": props.clearance_level,
            "region": props.region,
        })
    }

    fn local(record: &mut serde_json::Value) {
        record["sitekey"] = "1x00000000000000000000AA".into();
        record["secret"] = "1x0000000000000000000000000000000AA".into();
    }
}
