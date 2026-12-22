//! Media Transformations: a clip, a frame or the sound of a video.
//!
//! ```no_run
//! use std::time::Duration;
//! use spelter::prelude::*;
//! use spelter_cloudflare::media::{self, Clip, Size};
//! use spelter_cloudflare::worker::{Request, Response};
//!
//! #[derive(Bindings)]
//! pub struct VideoDeps {
//!     media: media::Convert,
//! }
//!
//! async fn preview(deps: &VideoDeps, request: Request) -> Result<Response> {
//!     let clip = Clip {
//!         length: Some(Duration::from_secs(5)),
//!         size: Some(Size::width(480)),
//!         muted: true,
//!         ..Clip::default()
//!     };
//!     let made = deps.media.clip(request.into_inner().into_body(), clip).await?;
//!     Ok(made.into())
//! }
//! ```
//!
//! A video streams through: neither the one handed in nor the one made is held
//! in the Worker's memory, unless the program reads it with [`Made::bytes`].
//!
//! Only Cloudflare does this: in local development each method fails and says
//! so.

use std::time::Duration;

use bytes::Bytes;
use serde::Serialize;
use serde_json::{Value, json};
use spelter::{Bindings, Grant, Scope};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};

use crate::binding::Allow;
use crate::stream;
use crate::worker::{Body, Env, Response, StatusCode, Worker, header};

const BINDING: &str = "MEDIA";

/// The capability to [transform videos](https://developers.cloudflare.com/stream/transform-videos/bindings/)
/// the program hands it. It reaches no video kept in Cloudflare Stream. The
/// plan shows one `media` binding, and each transformation counts against the
/// account.
pub struct Convert(Backend);

enum Backend {
    Live(NativeMedia),
    #[cfg(all(feature = "testing", not(spelter_function)))]
    Answering(Answering),
}

#[cfg(all(feature = "testing", not(spelter_function)))]
type Answering = Box<dyn Fn(&Bytes, &Cut) -> spelter::Result<Made>>;

#[wasm_bindgen]
extern "C" {
    type NativeMedia;

    #[wasm_bindgen(method, catch)]
    fn input(this: &NativeMedia, video: &JsValue) -> Result<Transformer, JsValue>;

    type Transformer;

    #[wasm_bindgen(method, catch)]
    fn transform(this: &Transformer, how: &JsValue) -> Result<Transformer, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn output(this: &Transformer, how: &JsValue) -> Result<Transformed, JsValue>;

    type Transformed;

    #[wasm_bindgen(method, catch)]
    fn response(this: &Transformed) -> Result<::worker::js_sys::Promise, JsValue>;
}

impl Bindings<Worker> for Convert {
    type Wiring = String;

    fn grant(_: &Scope) -> spelter::Result<Grant<Worker, String>> {
        Ok(
            Grant::new("Cloudflare.Media.Convert", BINDING.to_owned()).allow(Allow::binding(
                BINDING,
                "media",
                [],
            )),
        )
    }

    async fn connect(name: String, env: &Env) -> spelter::Result<Self> {
        let binding = crate::binding::object(env, &name, "Media Transformations")?;
        Ok(Convert(Backend::Live(binding.unchecked_into())))
    }
}

/// How a picture takes a size of another shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fit {
    /// As large as fits.
    Contain,
    /// Filling the size, with what is outside cut off.
    Cover,
    /// As large as fits, never larger than it was.
    ScaleDown,
}

/// In pixels, [10 through 2000](https://developers.cloudflare.com/stream/transform-videos/bindings/).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Size {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fit: Option<Fit>,
}

impl Size {
    /// The height follows.
    pub fn width(width: u32) -> Self {
        Size {
            width: Some(width),
            ..Size::default()
        }
    }
}

/// An MP4 with part of a video.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clip {
    pub start: Duration,
    /// Without it, Cloudflare's own.
    pub length: Option<Duration>,
    pub muted: bool,
    pub size: Option<Size>,
}

/// One picture of a video.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    pub at: Duration,
    /// A PNG, not a JPEG.
    pub png: bool,
    pub size: Option<Size>,
}

/// An M4A with the sound of a video, or of part of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sound {
    pub start: Duration,
    /// Without it, Cloudflare's own.
    pub length: Option<Duration>,
}

/// What Cloudflare made, as it streams in, and its type, such as `video/mp4`.
#[derive(Debug)]
pub struct Made {
    pub content_type: String,
    pub body: Body,
}

impl Made {
    pub fn new(content_type: &str, body: impl Into<Body>) -> Self {
        Made {
            content_type: content_type.to_owned(),
            body: body.into(),
        }
    }

    /// Read to its end, all of it in memory.
    pub async fn bytes(self) -> spelter::Result<Bytes> {
        self.body.bytes().await
    }
}

impl From<Made> for Response {
    /// Status 200, with its `content-type`, streamed.
    fn from(made: Made) -> Response {
        let mut response = Response::new(StatusCode::OK, made.body);
        if let Ok(kind) = made.content_type.parse() {
            response.headers_mut().insert(header::CONTENT_TYPE, kind);
        }
        response
    }
}

/// What [`Convert::answering`] is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    Clip(Clip),
    Frame(Frame),
    Sound(Sound),
}

fn seconds(time: Duration) -> String {
    format!("{}s", time.as_secs_f64())
}

impl Cut {
    fn options(&self) -> (Value, Option<Size>) {
        let part = |mode: &str, start: Duration, length: Option<Duration>| {
            let mut options = json!({"mode": mode, "time": seconds(start)});
            if let Some(length) = length {
                options["duration"] = seconds(length).into();
            }
            options
        };
        match self {
            Cut::Clip(clip) => {
                let mut options = part("video", clip.start, clip.length);
                options["audio"] = json!(!clip.muted);
                (options, clip.size)
            }
            Cut::Frame(frame) => {
                let mut options = part("frame", frame.at, None);
                options["format"] = json!(if frame.png { "png" } else { "jpg" });
                (options, frame.size)
            }
            Cut::Sound(sound) => (part("audio", sound.start, sound.length), None),
        }
    }
}

impl Convert {
    /// Answer each method with `answer`, given the video and what is asked of
    /// it, for a native test.
    #[cfg(all(feature = "testing", not(spelter_function)))]
    pub fn answering(answer: impl Fn(&Bytes, &Cut) -> spelter::Result<Made> + 'static) -> Self {
        Convert(Backend::Answering(Box::new(answer)))
    }

    pub async fn clip(&self, video: impl Into<Body>, clip: Clip) -> spelter::Result<Made> {
        self.cut(video.into(), Cut::Clip(clip)).await
    }

    pub async fn frame(&self, video: impl Into<Body>, frame: Frame) -> spelter::Result<Made> {
        self.cut(video.into(), Cut::Frame(frame)).await
    }

    pub async fn sound(&self, video: impl Into<Body>, sound: Sound) -> spelter::Result<Made> {
        self.cut(video.into(), Cut::Sound(sound)).await
    }

    async fn cut(&self, video: Body, cut: Cut) -> spelter::Result<Made> {
        match &self.0 {
            Backend::Live(media) => {
                let (options, size) = cut.options();
                let mut handle = stream::said(media.input(&stream::body(video)))?;
                if let Some(size) = size {
                    handle = stream::said(handle.transform(&stream::object(&json!(size))?))?;
                }
                let made = stream::said(handle.output(&stream::object(&options)?))?;
                let made = stream::settled(made.response()).await?.unchecked_into();
                let made = ::worker::response_from_wasm(made).map_err(crate::refusal::worker)?;
                let (head, body) = made.map(Body::stream).into_parts();
                if !head.status.is_success() {
                    return Err(spelter::Error::msg(format!(
                        "Cloudflare did not convert the video ({}): {}",
                        head.status.as_u16(),
                        body.text().await?
                    )));
                }
                let content_type = head.headers.get(header::CONTENT_TYPE);
                let content_type = content_type.and_then(|kind| kind.to_str().ok());
                Ok(Made::new(content_type.unwrap_or_default(), body))
            }
            #[cfg(all(feature = "testing", not(spelter_function)))]
            Backend::Answering(answer) => answer(&video.bytes().await?, &cut),
        }
    }
}

#[cfg(all(test, feature = "testing"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn each_cut_asks_for_what_cloudflare_calls_it() {
        let media = Convert::answering(|video, cut| {
            assert_eq!(video, "video");
            let (options, size) = cut.options();
            Ok(Made::new(&json!(size).to_string(), options.to_string()))
        });
        let clip = Clip {
            start: Duration::from_millis(1500),
            length: Some(Duration::from_secs(5)),
            muted: true,
            size: Some(Size::width(480)),
        };
        let clip = media.clip("video", clip).await.unwrap();
        assert_eq!(clip.content_type, r#"{"width":480}"#);
        let asked = async |made: Made| {
            serde_json::from_slice::<Value>(&made.bytes().await.unwrap()).unwrap()
        };
        let video = json!({"mode": "video", "time": "1.5s", "duration": "5s", "audio": false});
        assert_eq!(asked(clip).await, video);
        let frame = media.frame("video", Frame::default()).await.unwrap();
        let still = json!({"mode": "frame", "time": "0s", "format": "jpg"});
        assert_eq!(asked(frame).await, still);
        let sound = media.sound("video", Sound::default()).await.unwrap();
        assert_eq!(asked(sound).await, json!({"mode": "audio", "time": "0s"}));
        let streamed: Response = Made::new("audio/mp4", "sound").into();
        assert_eq!(streamed.headers()["content-type"], "audio/mp4");
    }
}
