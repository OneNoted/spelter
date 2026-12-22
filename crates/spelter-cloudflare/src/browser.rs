//! Browser Run: web pages rendered by a browser of Cloudflare's, and read as
//! Markdown, HTML, links, elements, an image, a PDF or a type of the program.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::{browser::{self, Extract, Page}, worker::{Request, Response}};
//!
//! #[derive(Bindings)]
//! pub struct ReaderDeps {
//!     browser: browser::Run,
//! }
//!
//! #[derive(serde::Deserialize)]
//! struct Product { name: String, price: f64 }
//!
//! async fn read(deps: &ReaderDeps, _: Request) -> Result<Response> {
//!     let page = Page::at("https://shop.example.com/tea").wait_for(".price");
//!     let wanted = Extract::new("the product's name and price").schema(serde_json::json!({
//!         "type": "object",
//!         "properties": {"name": {"type": "string"}, "price": {"type": "number"}},
//!     }));
//!     let product: Product = deps.browser.json(&page, &wanted).await?.value;
//!     Ok(Response::ok(format!("{} costs {}", product.name, product.price)))
//! }
//! ```
//!
//! Each method is a [quick action](https://developers.cloudflare.com/browser-rendering/),
//! and [`Run::fetch`] reaches the binding itself, for a program that drives
//! the browser. Local Wrangler runs a Chrome of its own, which it downloads
//! on first use, and answers [`Run::json`] with a placeholder in the shape of
//! the schema.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use spelter::{Bindings, Grant, Scope};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::binding::Allow;
use crate::stream;
use crate::worker::{Body, Env, Request, Response, Target, Worker};

const BINDING: &str = "BROWSER";

/// The capability to render any page a browser of Cloudflare's can reach.
/// The plan shows one `browser` binding, and [browser time](https://developers.cloudflare.com/browser-rendering/pricing/)
/// counts against the account.
pub struct Run(Backend);

enum Backend {
    Live(NativeBrowser),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(Answering),
}

#[cfg(all(feature = "testing", not(spelter_function)))]
type Answering = Box<
    dyn Fn(
        &'static str,
        Value,
    ) -> spelter::futures::future::LocalBoxFuture<'static, spelter::Result<Response>>,
>;

#[wasm_bindgen]
extern "C" {
    #[derive(Clone)]
    type NativeBrowser;

    #[wasm_bindgen(method, catch, js_name = quickAction)]
    fn quick_action(
        this: &NativeBrowser,
        action: &str,
        options: &JsValue,
    ) -> Result<::worker::js_sys::Promise, JsValue>;
}

impl Bindings<Worker> for Run {
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        Ok(
            Grant::new("Cloudflare.Browser.Run", BINDING.to_owned()).allow(Allow::binding(
                BINDING,
                "browser",
                [],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let binding = crate::binding::object(env, &name, "Browser Run")?;
        Ok(Run(Backend::Live(binding.unchecked_into())))
    }
}

/// When a page counts as loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Loaded {
    Load,
    DomContentLoaded,
    /// No request for half a second.
    NetworkIdle0,
    /// At most two requests for half a second.
    NetworkIdle2,
}

/// A page to render, and how. Times are at most a minute or two, as
/// [Cloudflare's options](https://developers.cloudflare.com/browser-rendering/workers-bindings/)
/// say.
#[derive(Clone, PartialEq)]
pub struct Page(Map<String, Value>);

impl std::fmt::Debug for Page {
    /// Where it is, without what may be a secret: its query, credentials,
    /// headers and cookies.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(url) = self.0.get("url").and_then(Value::as_str) else {
            return f.write_str("Page(html)");
        };
        let url = url.parse::<http::Uri>().unwrap_or_default();
        let (Some(scheme), Some(host)) = (url.scheme_str(), url.host()) else {
            return f.write_str("Page(not a full URL)");
        };
        write!(f, "Page({scheme}://{host}")?;
        if let Some(port) = url.port() {
            write!(f, ":{port}")?;
        }
        write!(f, "{})", url.path())
    }
}

impl Page {
    /// The page at this full URL.
    pub fn at(url: &str) -> Self {
        Page(Map::from_iter([("url".to_owned(), url.into())]))
    }

    /// A page with this HTML.
    pub fn html(html: &str) -> Self {
        Page(Map::from_iter([("html".to_owned(), html.into())]))
    }

    /// Set any other [option](https://developers.cloudflare.com/browser-rendering/workers-bindings/)
    /// of Cloudflare's by its name, such as `cookies`.
    pub fn with(mut self, option: &str, value: impl Into<Value>) -> Self {
        self.0.insert(option.to_owned(), value.into());
        self
    }

    fn navigation(mut self, option: &str, value: Value) -> Self {
        let navigation = self.0.entry("gotoOptions").or_insert_with(|| json!({}));
        navigation[option] = value;
        self
    }

    pub fn wait_until(self, loaded: Loaded) -> Self {
        self.navigation("waitUntil", json!(loaded))
    }

    /// The longest the page may take to load.
    pub fn timeout(self, longest: Duration) -> Self {
        self.navigation("timeout", json!(longest.as_millis() as u64))
    }

    /// Wait until an element matches this CSS selector.
    pub fn wait_for(self, selector: &str) -> Self {
        self.with("waitForSelector", json!({"selector": selector}))
    }

    pub fn viewport(self, width: u32, height: u32) -> Self {
        self.with("viewport", json!({"width": width, "height": height}))
    }

    /// Send this header with every request the page makes, to any host.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        let headers = self.0.entry("setExtraHTTPHeaders");
        headers.or_insert_with(|| json!({}))[name] = value.into();
        self
    }

    /// Answer the site's HTTP authentication.
    pub fn credentials(self, user: &str, password: &spelter::Secret<String>) -> Self {
        let credentials = json!({"username": user, "password": password.expose()});
        self.with("authenticate", credentials)
    }

    /// How long Cloudflare may answer from an earlier run: 5 seconds without
    /// this, and none for zero.
    pub fn cached_for(self, longest: Duration) -> Self {
        self.with("cacheTTL", longest.as_secs())
    }
}

/// What a quick action read, and the page it read it from.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer<T> {
    pub value: T,
    /// The page's own HTTP status. A page that answers 404 is still read.
    pub status: u16,
    pub title: String,
    /// Where redirects led, if Cloudflare says.
    pub url: Option<String>,
}

/// Which links [`Run::links`] returns.
#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Links {
    #[serde(rename = "visibleLinksOnly")]
    pub visible_only: bool,
    #[serde(rename = "excludeExternalLinks")]
    pub same_site_only: bool,
}

/// The elements one selector matched.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Matched {
    pub selector: String,
    #[serde(rename = "results")]
    pub elements: Vec<Element>,
}

/// Sizes and places are in pixels.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Element {
    pub html: String,
    pub text: String,
    pub width: f64,
    pub height: f64,
    pub top: f64,
    pub left: f64,
    #[serde(deserialize_with = "attributes")]
    pub attributes: BTreeMap<String, String>,
}

fn attributes<'de, D: serde::Deserializer<'de>>(
    from: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    #[derive(Deserialize)]
    struct Attribute {
        name: String,
        value: String,
    }
    let all = Vec::<Attribute>::deserialize(from)?;
    Ok(all.into_iter().map(|a| (a.name, a.value)).collect())
}

/// A page's HTML and a PNG of it, from one rendering.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub html: String,
    pub screenshot: Bytes,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Picture {
    #[default]
    Png,
    Jpeg,
    Webp,
}

#[derive(Clone, Debug, Default)]
pub struct Screenshot {
    pub format: Picture,
    /// 0 through 100, for a JPEG or a WebP.
    pub quality: Option<u8>,
    /// The whole page, not only the viewport.
    pub full_page: bool,
    /// Only the first element this CSS selector matches.
    pub selector: Option<String>,
    /// Leave a page without a background transparent, in a PNG.
    pub transparent: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Paper {
    #[default]
    Letter,
    Legal,
    Tabloid,
    Ledger,
    A0,
    A1,
    A2,
    A3,
    A4,
    A5,
    A6,
}

#[derive(Clone, Debug, Default)]
pub struct Pdf {
    pub paper: Paper,
    pub landscape: bool,
    /// Print background colors and images.
    pub background: bool,
    /// Such as `1-3, 5`.
    pub pages: Option<String>,
    /// On every side, such as `1cm`.
    pub margin: Option<String>,
}

/// What [`Run::json`] reads from a page, with an AI model.
#[derive(Clone, Debug, PartialEq)]
pub struct Extract(Value);

impl Extract {
    /// In words.
    pub fn new(prompt: &str) -> Self {
        Extract(json!({"prompt": prompt}))
    }

    /// The [JSON Schema](https://developers.cloudflare.com/workers-ai/json-mode/)
    /// the answer follows. Without one the model chooses its shape.
    pub fn schema(mut self, schema: Value) -> Self {
        self.0["response_format"] = json!({"type": "json_schema", "json_schema": schema});
        self
    }
}

#[derive(Deserialize)]
struct Success {
    success: bool,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    meta: Meta,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Meta {
    status: u16,
    title: String,
    final_url: Option<String>,
}

impl Run {
    /// Answer each quick action with `answer`, given its name and
    /// Cloudflare's options, for a native test. [`found`] makes the answer of
    /// a page that was read, and a [`Response::json`] with another status one
    /// that failed.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering<F, Fut>(answer: F) -> Self
    where
        F: Fn(&'static str, Value) -> Fut + 'static,
        Fut: Future<Output = spelter::Result<Response>> + 'static,
    {
        Run(Backend::Answering(Box::new(move |action, options| {
            Box::pin(answer(action, options))
        })))
    }

    /// The page as Markdown.
    pub async fn markdown(&self, page: &Page) -> spelter::Result<Answer<String>> {
        self.read("markdown", page, json!({})).await
    }

    /// The page's HTML once its scripts have run.
    pub async fn content(&self, page: &Page) -> spelter::Result<Answer<String>> {
        self.read("content", page, json!({})).await
    }

    pub async fn links(&self, page: &Page, links: Links) -> spelter::Result<Answer<Vec<String>>> {
        self.read("links", page, json!(links)).await
    }

    /// The elements each CSS selector matches.
    pub async fn scrape(
        &self,
        page: &Page,
        selectors: &[&str],
    ) -> spelter::Result<Answer<Vec<Matched>>> {
        let elements: Vec<Value> = (selectors.iter())
            .map(|selector| json!({"selector": selector}))
            .collect();
        self.read("scrape", page, json!({"elements": elements}))
            .await
    }

    pub async fn snapshot(&self, page: &Page) -> spelter::Result<Answer<Snapshot>> {
        #[derive(Deserialize)]
        struct Both {
            content: String,
            screenshot: String,
        }
        let both: Answer<Both> = self.read("snapshot", page, json!({})).await?;
        let screenshot = base64::engine::general_purpose::STANDARD.decode(&both.value.screenshot);
        let screenshot = screenshot.map_err(|error| {
            spelter::Error::msg(format!(
                "the quick action snapshot answered an image that is not base64: {error}"
            ))
        })?;
        Ok(Answer {
            value: Snapshot {
                html: both.value.content,
                screenshot: screenshot.into(),
            },
            status: both.status,
            title: both.title,
            url: both.url,
        })
    }

    /// The bytes of the image.
    pub async fn screenshot(&self, page: &Page, how: &Screenshot) -> spelter::Result<Bytes> {
        let mut image = json!({
            "type": how.format, "fullPage": how.full_page, "omitBackground": how.transparent,
        });
        if let Some(quality) = how.quality {
            image["quality"] = quality.into();
        }
        let mut options = json!({"screenshotOptions": image});
        if let Some(selector) = &how.selector {
            options["selector"] = json!(selector);
        }
        self.file("screenshot", page, options).await
    }

    /// The bytes of the document.
    pub async fn pdf(&self, page: &Page, how: &Pdf) -> spelter::Result<Bytes> {
        let mut document = json!({
            "format": how.paper, "landscape": how.landscape, "printBackground": how.background,
        });
        if let Some(pages) = &how.pages {
            document["pageRanges"] = json!(pages);
        }
        if let Some(margin) = &how.margin {
            document["margin"] =
                json!({"top": margin, "right": margin, "bottom": margin, "left": margin});
        }
        self.file("pdf", page, json!({"pdfOptions": document}))
            .await
    }

    /// What an AI model finds in the page, as a type of the program. An
    /// answer that does not read as `T` is an error.
    pub async fn json<T: DeserializeOwned>(
        &self,
        page: &Page,
        wanted: &Extract,
    ) -> spelter::Result<Answer<T>> {
        self.read("json", page, wanted.0.clone()).await
    }

    /// Send a request to the binding itself, as a library that [drives the
    /// browser](https://developers.cloudflare.com/browser-rendering/puppeteer/)
    /// does.
    pub async fn fetch(&self, request: Request) -> spelter::Result<Response> {
        match &self.0 {
            Backend::Live(browser) => {
                let fetcher: ::worker::worker_sys::Fetcher = browser.clone().unchecked_into();
                Target::Live(::worker::Fetcher::from(fetcher))
                    .fetch(request)
                    .await
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Answering(_) => Err(spelter::Error::invalid(
                "browser::Run::answering answers quick actions, not requests",
            )),
        }
    }

    async fn read<T: DeserializeOwned>(
        &self,
        action: &'static str,
        page: &Page,
        options: Value,
    ) -> spelter::Result<Answer<T>> {
        let (_, bytes) = self.answer(action, page, options).await?;
        let unread = |error: serde_json::Error| {
            spelter::Error::msg(format!(
                "the quick action {action} answered something that does not read as {}: {error}",
                std::any::type_name::<T>()
            ))
        };
        let answer: Success = serde_json::from_slice(&bytes).map_err(unread)?;
        if !answer.success || answer.result.is_null() {
            return Err(refused(action, 200, &bytes));
        }
        Ok(Answer {
            value: serde_json::from_value(answer.result).map_err(unread)?,
            status: answer.meta.status,
            title: answer.meta.title,
            url: answer.meta.final_url,
        })
    }

    async fn file(
        &self,
        action: &'static str,
        page: &Page,
        options: Value,
    ) -> spelter::Result<Bytes> {
        let (is_json, bytes) = self.answer(action, page, options).await?;
        match is_json {
            true => Err(refused(action, 200, &bytes)),
            false => Ok(bytes),
        }
    }

    /// The body, and whether it says it is JSON.
    async fn answer(
        &self,
        action: &'static str,
        page: &Page,
        options: Value,
    ) -> spelter::Result<(bool, Bytes)> {
        let mut all = page.0.clone();
        if let Value::Object(options) = options {
            all.extend(options);
        }
        let response = match &self.0 {
            Backend::Live(browser) => {
                let options = stream::object(&Value::Object(all))?;
                let answered = stream::settled(browser.quick_action(action, &options)).await;
                let answered = answered.map_err(|error| {
                    match error.to_string().contains("\"quickAction\"") {
                        true => spelter::Error::invalid(
                            "this Wrangler has no quick actions in local development, which came with 4.162; get a newer one with npm install -g wrangler@4",
                        ),
                        false => error,
                    }
                })?;
                let answered = ::worker::response_from_wasm(answered.unchecked_into());
                Response::from(answered.map_err(crate::refusal::worker)?.map(Body::stream))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Answering(answer) => answer(action, Value::Object(all)).await?,
        };
        let response = response.into_inner();
        let status = response.status();
        let content_type = response.headers().get(http::header::CONTENT_TYPE);
        let is_json =
            content_type.is_some_and(|kind| kind.as_bytes().starts_with(b"application/json"));
        let bytes = response.into_body().bytes().await?;
        match status.is_success() && !bytes.is_empty() {
            true => Ok((is_json, bytes)),
            false => Err(refused(action, status.as_u16(), &bytes)),
        }
    }
}

/// The answer to a quick action that read `result`, for [`Run::answering`].
#[cfg(all(feature = "testing", not(spelter_function)))]
pub fn found(result: impl Serialize) -> spelter::Result<Response> {
    let meta = json!({"status": 200, "title": ""});
    Response::json(&json!({"success": true, "result": result, "meta": meta}))
}

fn refused(action: &str, status: u16, body: &[u8]) -> spelter::Error {
    let answer: Value = serde_json::from_slice(body).unwrap_or_default();
    let errors = answer["errors"].as_array().into_iter().flatten();
    let said = |error: &Value| {
        let message = error["message"].as_str()?;
        let words = message.split_whitespace().collect::<Vec<_>>().join(" ");
        Some(match error["detail"].as_str() {
            Some(detail) => format!("{words} ({detail})"),
            None => words,
        })
    };
    let said: Vec<String> = errors.filter_map(said).collect();
    let said = match said.is_empty() {
        true => "Cloudflare gave no reason".to_owned(),
        false => said.join("; "),
    };
    if said.contains("No usable sandbox") {
        return spelter::Error::invalid(
            "local Wrangler could not start its Chrome, because this system denies it a sandbox, as Ubuntu does from 23.10; Chrome says what to change at https://chromium.googlesource.com/chromium/src/+/main/docs/security/apparmor-userns-restrictions.md",
        );
    }
    if said.contains("providers failed for chrome") {
        return spelter::Error::invalid(format!(
            "local Wrangler has no Chrome to render the page in and could not download one, as it does on first use: {said}"
        ));
    }
    let kind = match status {
        400 => spelter::ErrorKind::Invalid,
        429 => spelter::ErrorKind::NotReady,
        _ => spelter::ErrorKind::Other,
    };
    spelter::Error::new(
        kind,
        format!("the quick action {action} failed ({status}): {said}"),
    )
}

#[cfg(not(spelter_function))]
pub(crate) fn too_early(date: &str) -> Option<String> {
    // https://developers.cloudflare.com/browser-rendering/workers-bindings/
    const DATE: &str = "2026-03-24";
    (date < DATE).then(|| format!(
        "the binding {BINDING} runs quick actions, which need a compatibility date of {DATE} or later, and the Worker has {date}: write .compatibility_date(\"{DATE}\") or a later date"
    ))
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;

    fn failing(status: u16, body: Value) -> Run {
        Run::answering(move |_, _| {
            let mut answer = Response::json(&body).unwrap();
            *answer.status_mut() = http::StatusCode::from_u16(status).unwrap();
            async { Ok(answer) }
        })
    }

    #[tokio::test]
    async fn a_page_is_read_with_its_options_into_a_type_of_the_program() {
        let browser = Run::answering(|action, options| async move {
            assert_eq!(options["url"], "https://a.example/");
            assert_eq!(options["gotoOptions"]["waitUntil"], "networkidle0");
            match action {
                "json" => found(json!({"price": 3.5})),
                "screenshot" => {
                    let image = &options["screenshotOptions"];
                    assert_eq!(
                        (&image["type"], &image["quality"]),
                        (&json!("jpeg"), &json!(80))
                    );
                    Ok(Response::new(http::StatusCode::OK, vec![0xffu8, 0xd8]))
                }
                "scrape" => found(json!([{"selector": "h1", "results": [{
                    "html": "hi", "text": "hi", "width": 1904, "height": 37, "top": 8, "left": 8,
                    "attributes": [{"name": "id", "value": "a"}],
                }]}])),
                "snapshot" => found(json!({"content": "<p>", "screenshot": "aGk="})),
                other => panic!("{other}"),
            }
        });
        #[derive(Debug, Deserialize)]
        struct Tea {
            price: f64,
        }
        let page = Page::at("https://a.example/").wait_until(Loaded::NetworkIdle0);
        let tea: Answer<Tea> = browser.json(&page, &Extract::new("price")).await.unwrap();
        assert_eq!((tea.value.price, tea.status), (3.5, 200));
        let jpeg = Screenshot {
            format: Picture::Jpeg,
            quality: Some(80),
            ..Screenshot::default()
        };
        let shot = browser.screenshot(&page, &jpeg).await.unwrap();
        assert_eq!(shot, vec![0xff, 0xd8]);
        let headings = browser.scrape(&page, &["h1"]).await.unwrap().value;
        assert_eq!(headings[0].elements[0].attributes["id"], "a");
        let both = browser.snapshot(&page).await.unwrap().value;
        assert_eq!(
            (both.html.as_str(), &both.screenshot[..]),
            ("<p>", &b"hi"[..])
        );
        let odd: spelter::Result<Answer<Vec<u8>>> = browser.json(&page, &Extract::new("")).await;
        let odd = odd.unwrap_err().to_string();
        assert!(odd.starts_with("the quick action json answered something that does not read as alloc::vec::Vec<u8>: "), "{odd}");
    }

    #[tokio::test]
    async fn a_page_that_fails_is_an_error_in_cloudflares_words_and_never_empty() {
        let page = Page::at("nowhere").header("authorization", "Bearer s3cret");
        assert_eq!(format!("{page:?}"), "Page(not a full URL)");
        let cases = [
            (
                failing(
                    400,
                    json!({"success": false, "errors": [{"code": "invalid_format", "path": ["url"], "message": "Invalid URL"}]}),
                ),
                "the quick action markdown failed (400): Invalid URL",
            ),
            (
                failing(
                    422,
                    json!({"success": false, "errors": [{"code": 5005, "message": "DNS resolution failed", "detail": "net::ERR_NAME_NOT_RESOLVED"}]}),
                ),
                "the quick action markdown failed (422): DNS resolution failed (net::ERR_NAME_NOT_RESOLVED)",
            ),
            (
                failing(
                    500,
                    json!({"success": false, "errors": [{"code": 2000, "message": "All providers failed for chrome 152:\n  - DefaultProvider: connect ECONNREFUSED"}]}),
                ),
                "local Wrangler has no Chrome to render the page in and could not download one, as it does on first use: All providers failed for chrome 152: - DefaultProvider: connect ECONNREFUSED",
            ),
            (
                failing(200, json!({"success": true, "result": null})),
                "the quick action markdown failed (200): Cloudflare gave no reason",
            ),
            (
                failing(
                    200,
                    json!({"success": false, "errors": [{"message": "Too busy"}]}),
                ),
                "the quick action markdown failed (200): Too busy",
            ),
        ];
        for (browser, says) in cases {
            let refused = browser.markdown(&page).await.unwrap_err();
            assert_eq!(refused.to_string(), says);
        }
        let busy = || {
            failing(
                200,
                json!({"success": false, "errors": [{"message": "Too busy"}]}),
            )
        };
        let picture = busy().screenshot(&page, &Screenshot::default()).await;
        let document = busy().pdf(&page, &Pdf::default()).await;
        for (action, file) in [("screenshot", picture), ("pdf", document)] {
            let says = format!("the quick action {action} failed (200): Too busy");
            assert_eq!(file.unwrap_err().to_string(), says);
        }
    }

    #[tokio::test]
    async fn credentials_reach_the_browser_and_are_not_printed() {
        let page = Page::at("https://ada:s3cret@a.example:8443/b?token=s3cret#s3cret")
            .credentials("ada", &spelter::Secret::new("s3cret".to_owned()))
            .header("authorization", "Bearer s3cret")
            .with("cookies", json!([{"name": "session", "value": "s3cret"}]));
        assert_eq!(format!("{page:?}"), "Page(https://a.example:8443/b)");
        let browser = Run::answering(|_, options| async move {
            let given = json!({"username": "ada", "password": "s3cret"});
            assert_eq!(options["authenticate"], given);
            assert_eq!(
                options["setExtraHTTPHeaders"]["authorization"],
                "Bearer s3cret"
            );
            found("read")
        });
        assert_eq!(browser.markdown(&page).await.unwrap().value, "read");
    }
}
