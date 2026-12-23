use std::collections::HashMap;

pub use lambda_http::{Body, Request, RequestExt, Response};
pub use lambda_runtime::{Context, Diagnostic};
use spelter::Error;
use spelter::futures::future::LocalBoxFuture;
use spelter::prelude::*;

use super::trigger::Respond;

pub(crate) fn elsewhere() -> Error {
    Error::invalid("a Lambda function does not run in WebAssembly")
}

/// What Lambda hands a running function.
pub struct Env {
    variables: HashMap<String, String>,
}

impl Env {
    pub fn var(&self, name: &str) -> Option<&str> {
        self.variables.get(name).map(String::as_str)
    }
}

pub(super) fn context() -> Option<Context> {
    None
}

pub(super) fn http<B>(
    _: B,
    _: Respond<B, Request, Response<Body>>,
) -> LocalBoxFuture<'static, Result<()>> {
    Box::pin(async { Err(elsewhere()) })
}

pub(super) fn events<A, B, E, O>(
    _: B,
    _: fn(A) -> E,
    _: Respond<B, E, O>,
) -> LocalBoxFuture<'static, Result<()>> {
    Box::pin(async { Err(elsewhere()) })
}

/// The names a handler takes from
/// [`lambda_runtime`](https://docs.rs/lambda_runtime), which does not build
/// for WebAssembly.
pub mod lambda_runtime {
    use std::sync::Arc;

    pub type Error = Box<dyn std::error::Error + Send + Sync + 'static>;

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Config {
        pub function_name: String,
        pub memory: i32,
        pub version: String,
        pub log_stream: String,
        pub log_group: String,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct Context {
        pub request_id: String,
        pub deadline: u64,
        pub invoked_function_arn: String,
        pub xray_trace_id: Option<String>,
        pub tenant_id: Option<String>,
        pub env_config: Arc<Config>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Diagnostic {
        pub error_type: String,
        pub error_message: String,
    }
}

/// The names a handler takes from [`lambda_http`](https://docs.rs/lambda_http),
/// which does not build for WebAssembly.
pub mod lambda_http {
    use std::future::{Ready, ready};

    pub use super::lambda_runtime::{Context, Error};
    pub use aws_lambda_events::encodings::Body;
    pub use aws_lambda_events::query_map::QueryMap;
    pub use http::{self, Response, StatusCode};

    pub type Request = http::Request<Body>;

    pub trait RequestExt {
        fn raw_http_path(&self) -> &str;

        fn query_string_parameters(&self) -> QueryMap {
            QueryMap::default()
        }

        fn query_string_parameters_ref(&self) -> Option<&QueryMap> {
            None
        }

        fn path_parameters(&self) -> QueryMap {
            QueryMap::default()
        }

        fn path_parameters_ref(&self) -> Option<&QueryMap> {
            None
        }

        fn stage_variables(&self) -> QueryMap {
            QueryMap::default()
        }

        fn stage_variables_ref(&self) -> Option<&QueryMap> {
            None
        }

        fn lambda_context(&self) -> Context {
            Context::default()
        }

        fn lambda_context_ref(&self) -> Option<&Context> {
            None
        }
    }

    impl<B> RequestExt for http::Request<B> {
        fn raw_http_path(&self) -> &str {
            self.uri().path()
        }
    }

    pub trait IntoResponse: Sized {
        fn into_response(self) -> Ready<Response<Body>> {
            ready(Response::default())
        }
    }

    impl<B: Into<Body>> IntoResponse for Response<B> {}

    macro_rules! answers {
        ($($body:ty),*) => {$(
            impl IntoResponse for $body {}
            impl IntoResponse for (StatusCode, $body) {}
        )*};
    }

    answers!(String, &str, &[u8], Vec<u8>, serde_json::Value);
}
