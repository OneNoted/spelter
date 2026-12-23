use std::hash::{BuildHasher, Hasher, RandomState};
use std::time::{Duration, SystemTime};

use aws_config::SdkConfig;
use aws_credential_types::{Credentials, provider::ProvideCredentials};
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningInstructions};
use aws_sigv4::http_request::{SigningSettings, sign};
use aws_sigv4::sign::v4;
use aws_smithy_http_client::{Connector, proxy::ProxyConfig, tls};
use aws_smithy_runtime_api::client::http::{HttpConnector, HttpConnectorSettings};
use aws_smithy_runtime_api::client::identity::Identity;
use aws_smithy_runtime_api::http::Request as HttpRequest;
use aws_smithy_types::{body::SdkBody, byte_stream::ByteStream};
use bytes::Bytes;
use http::{Request, Response};
use spelter::futures::stream::{self, StreamExt};
use spelter::{Error, Result};

use crate::again::{Line, Unread};

pub(crate) struct Direct {
    connector: Connector,
    config: SdkConfig,
    pub(crate) region: String,
}

impl Direct {
    pub(crate) fn new(config: &SdkConfig) -> Result<Self> {
        let region = config.region().map(ToString::to_string);
        Ok(Direct {
            connector: connector(),
            config: config.clone(),
            region: region.ok_or_else(|| Error::invalid("AWS region is not configured"))?,
        })
    }
}

pub(crate) fn connector() -> Connector {
    // https://docs.aws.amazon.com/sdkref/latest/guide/feature-smart-config-defaults.html
    let connect = Duration::from_millis(3100);
    let settings = HttpConnectorSettings::builder().connect_timeout(connect);
    Connector::builder()
        .proxy_config(ProxyConfig::from_env())
        .connector_settings(settings.build())
        .tls_provider(tls::Provider::Rustls(
            tls::rustls_provider::CryptoMode::AwsLc,
        ))
        .build()
}

fn invalid(error: impl std::fmt::Display) -> Error {
    Error::invalid(error.to_string())
}

fn lost(error: impl std::error::Error) -> Error {
    let mut said = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        said.push_str(&format!(": {error}"));
        cause = error.source();
    }
    Error::not_ready(said)
}

impl Line for Direct {
    async fn fetch(&self, request: Request<Bytes>) -> Result<Response<Unread>> {
        let source = self.config.credentials_provider();
        let source = source.ok_or_else(|| invalid("AWS credentials are not configured"))?;
        let credentials = source.provide_credentials().await.map_err(invalid)?;
        let uri = match (self.config.endpoint_url(), request.uri().path_and_query()) {
            (Some(at), Some(path)) => format!("{}{path}", at.trim_end_matches('/')),
            _ => request.uri().to_string(),
        };
        let method = request.method().as_str();
        let headers = request.headers().iter();
        let headers = headers.map(|(name, value)| Ok((name.as_str(), value.to_str()?)));
        let headers: Vec<(&str, &str)> = headers.collect::<Result<_>>()?;
        let of = ("bedrock", self.region.as_str());
        let now = self.config.time_source();
        let now = now.map_or_else(SystemTime::now, |source| source.now());
        let signed = signed(method, &uri, &headers, request.body(), of, credentials, now)?;
        let mut sent = HttpRequest::new(SdkBody::from(request.body().clone()));
        sent.set_method(method).map_err(invalid)?;
        sent.set_uri(uri).map_err(invalid)?;
        for (name, value) in headers.into_iter().chain(signed.headers()) {
            sent.headers_mut().insert(name.to_owned(), value.to_owned());
        }
        let answered = self.connector.call(sent).await.map_err(lost)?;
        let mut response = Response::builder().status(answered.status().as_u16());
        for (name, value) in answered.headers() {
            response = response.header(name, value);
        }
        let body = ByteStream::new(answered.into_body());
        let body = stream::try_unfold(body, |mut body| async {
            let bytes = body.try_next().await.map_err(lost)?;
            Ok(bytes.map(|bytes| (bytes, body)))
        });
        response.body(body.boxed()).map_err(invalid)
    }

    fn pause(&self, duration: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(duration)
    }

    fn chance(&self) -> f64 {
        RandomState::new().build_hasher().finish() as f64 / u64::MAX as f64
    }
}

pub(crate) fn signed(
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    (service, region): (&str, &str),
    credentials: Credentials,
    time: SystemTime,
) -> Result<SigningInstructions> {
    let identity: Identity = credentials.into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(service)
        .time(time)
        .settings(SigningSettings::default())
        .build()
        .map_err(invalid)?
        .into();
    let body = SignableBody::Bytes(body);
    let request = SignableRequest::new(method, uri, headers.iter().copied(), body);
    let request = request.map_err(invalid)?;
    let signed = sign(request, &params).map_err(invalid)?;
    Ok(signed.into_parts().0)
}
