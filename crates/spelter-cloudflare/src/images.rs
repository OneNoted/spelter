//! Images: what an image is, and an image made from others.
//!
//! ```no_run
//! use spelter::prelude::*;
//! use spelter_cloudflare::images::{self, Draw, Fit, Format, Image, Output, Resize};
//! use spelter_cloudflare::worker::{Request, Response};
//!
//! #[derive(Bindings)]
//! pub struct PhotoDeps {
//!     images: images::Edit,
//! }
//!
//! static LOGO: &[u8] = b"...";
//!
//! async fn thumbnail(deps: &PhotoDeps, request: Request) -> Result<Response> {
//!     let photo = Image::new(request.bytes().await?)
//!         .resize(Resize::to(400, 300).fit(Fit::Cover))
//!         .draw(Image::new(LOGO).resize(Resize::width(64)), Draw::at_bottom_right(8));
//!     let made = deps.images.render(photo, Output::new(Format::Webp).quality(80)).await?;
//!     Ok(made.into())
//! }
//! ```
//!
//! Local Wrangler does this with a library of its own, whose bytes differ.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spelter::{Bindings, Grant, Scope};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::binding::Allow;
use crate::stream;
use crate::worker::{Env, Response, StatusCode, Worker, header};

const BINDING: &str = "IMAGES";

/// The capability to [transform images](https://developers.cloudflare.com/images/transform-images/bindings/)
/// the program hands it. It reaches no image kept in Cloudflare Images. The
/// plan shows one `images` binding, and [each transformation](https://developers.cloudflare.com/images/pricing/)
/// counts against the account.
pub struct Edit(Backend);

enum Backend {
    Live(NativeImages),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering {
        info: Told,
        render: Made,
    },
}

#[cfg(all(feature = "testing", not(spelter_function)))]
type Told = Box<dyn Fn(&Bytes) -> spelter::Result<Info>>;
#[cfg(all(feature = "testing", not(spelter_function)))]
type Made = Box<dyn Fn(&Image, Output) -> spelter::Result<Rendered>>;

#[wasm_bindgen]
extern "C" {
    type NativeImages;

    #[wasm_bindgen(method, catch)]
    fn info(this: &NativeImages, image: &JsValue) -> Result<::worker::js_sys::Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn input(this: &NativeImages, image: &JsValue) -> Result<Transformer, JsValue>;

    type Transformer;

    #[wasm_bindgen(method, catch)]
    fn transform(this: &Transformer, how: &JsValue) -> Result<Transformer, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn draw(this: &Transformer, over: &Transformer, how: &JsValue) -> Result<Transformer, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn output(this: &Transformer, how: &JsValue) -> Result<::worker::js_sys::Promise, JsValue>;

    type Transformed;

    #[wasm_bindgen(method, catch, js_name = contentType)]
    fn content_type(this: &Transformed) -> Result<String, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn image(this: &Transformed) -> Result<JsValue, JsValue>;
}

impl Bindings<Worker> for Edit {
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        Ok(
            Grant::new("Cloudflare.Images.Edit", BINDING.to_owned()).allow(Allow::binding(
                BINDING,
                "images",
                [],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let binding = crate::binding::object(env, &name, "Cloudflare Images")?;
        Ok(Edit(Backend::Live(binding.unchecked_into())))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    /// Such as `image/png`.
    pub format: String,
    /// In pixels. `None` for an SVG, as are the others.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// In bytes.
    pub file_size: Option<u64>,
}

/// An image and what to do to it, in order.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    bytes: Bytes,
    steps: Vec<Step>,
}

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Transform(Value),
    Draw(Image, Draw),
}

/// How an image takes a size of another shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fit {
    /// As large as fits, never larger than it was.
    ScaleDown,
    /// As large as fits.
    Contain,
    /// Filling the size, with what is outside cut off.
    Cover,
    /// Like `Cover`, and never larger than it was.
    Crop,
    /// As large as fits, with the rest filled.
    Pad,
    /// Stretched.
    Squeeze,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Resize {
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fit: Option<Fit>,
}

impl Resize {
    pub fn to(width: u32, height: u32) -> Self {
        Resize {
            width: Some(width),
            height: Some(height),
            fit: None,
        }
    }

    /// The height follows.
    pub fn width(width: u32) -> Self {
        Resize {
            width: Some(width),
            height: None,
            fit: None,
        }
    }

    /// The width follows.
    pub fn height(height: u32) -> Self {
        Resize {
            width: None,
            height: Some(height),
            fit: None,
        }
    }

    pub fn fit(mut self, fit: Fit) -> Self {
        self.fit = Some(fit);
        self
    }
}

/// Clockwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    Quarter = 90,
    Half = 180,
    ThreeQuarters = 270,
}

/// Where one image goes over another: pixels from an edge, and in the middle
/// without one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Draw {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bottom: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right: Option<u32>,
    /// 0 through 1. Without it, 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opacity: Option<f64>,
    /// As a tile over the whole image.
    pub repeat: bool,
}

impl Draw {
    pub fn at_top_left(pixels: u32) -> Self {
        Draw {
            top: Some(pixels),
            left: Some(pixels),
            ..Draw::default()
        }
    }

    pub fn at_bottom_right(pixels: u32) -> Self {
        Draw {
            bottom: Some(pixels),
            right: Some(pixels),
            ..Draw::default()
        }
    }
}

impl Image {
    pub fn new(bytes: impl Into<Bytes>) -> Self {
        Image {
            bytes: bytes.into(),
            steps: Vec::new(),
        }
    }

    pub fn resize(self, size: Resize) -> Self {
        self.step(json!(size))
    }

    pub fn rotate(self, turn: Turn) -> Self {
        self.with("rotate", turn as u32)
    }

    /// Any other [parameter](https://developers.cloudflare.com/images/transform-images/transform-via-workers/#fetch-options)
    /// of Cloudflare's by its name, such as `blur`.
    pub fn with(self, parameter: &str, value: impl Into<Value>) -> Self {
        self.step(json!({parameter: value.into()}))
    }

    /// Draw `over` on top, with what is done to it done first.
    pub fn draw(mut self, over: Image, place: Draw) -> Self {
        self.steps.push(Step::Draw(over, place));
        self
    }

    fn step(mut self, transform: Value) -> Self {
        self.steps.push(Step::Transform(transform));
        self
    }

    fn handle(self, images: &NativeImages) -> spelter::Result<Transformer> {
        let mut handle = stream::said(images.input(&stream::of(self.bytes)))?;
        for step in self.steps {
            handle = stream::said(match step {
                Step::Transform(how) => handle.transform(&stream::object(&how)?),
                Step::Draw(over, place) => {
                    handle.draw(&over.handle(images)?, &stream::object(&json!(place))?)
                }
            })?;
        }
        Ok(handle)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Format {
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/gif")]
    Gif,
    #[serde(rename = "image/webp")]
    Webp,
    #[serde(rename = "image/avif")]
    Avif,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Output {
    format: Format,
    #[serde(skip_serializing_if = "Option::is_none")]
    quality: Option<u8>,
}

impl Output {
    pub fn new(format: Format) -> Self {
        Output {
            format,
            quality: None,
        }
    }

    /// 1 through 100.
    pub fn quality(mut self, quality: u8) -> Self {
        self.quality = Some(quality);
        self
    }
}

/// What Cloudflare made, and its type, such as `image/webp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    pub content_type: String,
    pub bytes: Bytes,
}

impl From<Rendered> for Response {
    /// Status 200, with its `content-type`.
    fn from(made: Rendered) -> Response {
        let mut response = Response::new(StatusCode::OK, made.bytes);
        if let Ok(kind) = made.content_type.parse() {
            response.headers_mut().insert(header::CONTENT_TYPE, kind);
        }
        response
    }
}

impl Edit {
    /// Answer [`Edit::info`] and [`Edit::render`] with these, for a native
    /// test, which can compare the [`Image`] it is given.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering(
        info: impl Fn(&Bytes) -> spelter::Result<Info> + 'static,
        render: impl Fn(&Image, Output) -> spelter::Result<Rendered> + 'static,
    ) -> Self {
        Edit(Backend::Answering {
            info: Box::new(info),
            render: Box::new(render),
        })
    }

    /// The format and size of an image. Bytes that are no image are an error.
    pub async fn info(&self, image: impl Into<Bytes>) -> spelter::Result<Info> {
        let image = image.into();
        match &self.0 {
            Backend::Live(images) => {
                let info = stream::settled(images.info(&stream::of(image))).await?;
                Ok(serde_wasm_bindgen::from_value(info)?)
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Answering { info, .. } => info(&image),
        }
    }

    /// Takes the image, so its bytes are let go of once Cloudflare has them.
    pub async fn render(&self, image: Image, output: Output) -> spelter::Result<Rendered> {
        if let Some(quality) = output
            .quality
            .filter(|quality| !(1..=100).contains(quality))
        {
            return Err(spelter::Error::invalid(format!(
                "the quality of an image is 1 through 100, not {quality}"
            )));
        }
        match &self.0 {
            Backend::Live(images) => {
                let handle = image.handle(images)?;
                let made = handle.output(&stream::object(&json!(output))?);
                let made: Transformed = stream::settled(made).await?.unchecked_into();
                Ok(Rendered {
                    content_type: stream::said(made.content_type())?,
                    bytes: stream::read(&stream::said(made.image())?).await?,
                })
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Answering { render, .. } => render(&image, output),
        }
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_image_carries_its_steps_in_order_and_comes_back_with_its_type() {
        let logo = || Image::new("logo").resize(Resize::width(64));
        let photo = Image::new("photo")
            .resize(Resize::to(400, 300).fit(Fit::ScaleDown))
            .rotate(Turn::Quarter)
            .draw(logo(), Draw::at_bottom_right(8));
        let steps = [
            Step::Transform(json!({"width": 400, "height": 300, "fit": "scale-down"})),
            Step::Transform(json!({"rotate": 90})),
            Step::Draw(logo(), Draw::at_bottom_right(8)),
        ];
        assert_eq!(photo.steps, steps);
        let images = Edit::answering(
            |_| Err(spelter::Error::msg("not an image")),
            |image, output| {
                assert_eq!(
                    json!(output),
                    json!({"format": "image/webp", "quality": 80})
                );
                Ok(Rendered {
                    content_type: "image/webp".to_owned(),
                    bytes: image.bytes.clone(),
                })
            },
        );
        let output = Output::new(Format::Webp);
        let made: Response = (images.render(photo.clone(), output.quality(80)).await)
            .unwrap()
            .into();
        assert_eq!(made.headers()["content-type"], "image/webp");
        let refused = images.render(photo, output.quality(0)).await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "the quality of an image is 1 through 100, not 0"
        );
        assert!(images.info("text").await.is_err());
    }
}
