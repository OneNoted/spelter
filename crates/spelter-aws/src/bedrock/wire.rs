use bytes::Bytes;
use http::{Method, Request, Response, Uri, header};
use percent_encoding::utf8_percent_encode;
use serde_json::Value;
use spelter::futures::stream::{self, BoxStream, StreamExt};
use spelter::{Error, ErrorKind, Result};

use super::Piece;
use crate::again::{self, Line, SEGMENT, Service, Unread};
use crate::refusal::{kind_of, refused};

pub(super) fn request(
    region: &str,
    model: &str,
    operation: &str,
    input: &Value,
) -> Result<Request<Bytes>> {
    let model = utf8_percent_encode(model, SEGMENT);
    let address = format!("https://bedrock-runtime.{region}.amazonaws.com/model/{model}");
    let mut request = Request::new(serde_json::to_vec(input)?.into());
    *request.method_mut() = Method::POST;
    let address = Uri::try_from(format!("{address}/{operation}"));
    *request.uri_mut() = address.map_err(|error| Error::invalid(error.to_string()))?;
    let json = header::HeaderValue::from_static("application/json");
    request.headers_mut().insert(header::CONTENT_TYPE, json);
    Ok(request)
}

pub(crate) async fn opened(line: &impl Line, request: Request<Bytes>) -> Result<Unread> {
    let answered = again::open(line, Service::Bedrock, request).await?;
    let (head, body) = answered.into_parts();
    body.map_err(|body| refused("Bedrock", Response::from_parts(head, ()), &body).1)
}

fn broke(why: &str) -> Error {
    Error::not_ready(format!("the model's answer broke off{why}"))
}

pub(super) fn pieces(unread: Unread) -> BoxStream<'static, Result<Piece>> {
    let reading = (unread, Vec::new(), false);
    stream::try_unfold(reading, |(mut unread, mut held, mut stopped)| async move {
        loop {
            if let Some((length, piece)) = framed(&held)? {
                held.drain(..length);
                let piece = piece?;
                stopped |= piece.stop_reason().is_some();
                return Ok(Some((piece, (unread, held, stopped))));
            }
            match unread.next().await {
                Some(Ok(bytes)) => held.extend_from_slice(&bytes),
                Some(Err(error)) => return Err(broke(&format!(": {error}"))),
                None if stopped && held.is_empty() => return Ok(None),
                None => return Err(broke("")),
            }
        }
    })
    .boxed()
}

// https://www.w3.org/TR/png-3/#D-CRCAppendix
pub(super) fn sum(bytes: &[u8]) -> u32 {
    let shifted = |crc: u32, _| (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
    let summed = |crc: u32, byte: &u8| (0..8).fold(crc ^ u32::from(*byte), shifted);
    !bytes.iter().fold(!0, summed)
}

// https://smithy.io/2.0/aws/amazon-eventstream.html
fn framed(held: &[u8]) -> Result<Option<(usize, Result<Piece>)>> {
    let odd = || Error::msg("Bedrock sent a stream that is not a sound event stream");
    let number = |at: usize| {
        let bytes = held.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(bytes) as usize)
    };
    let sound = |upto: usize| number(upto) == Some(sum(&held[..upto]) as usize);
    let (Some(length), Some(headers), Some(_)) = (number(0), number(4), number(8)) else {
        return Ok(None);
    };
    if !sound(8) || length > 24 << 20 || length < headers.saturating_add(16) {
        return Err(odd());
    }
    let Some(frame) = held.get(..length) else {
        return Ok(None);
    };
    if !sound(length - 4) {
        return Err(odd());
    }
    let (headers, body) = frame[12..length - 4].split_at(headers);
    let headers = named(headers).ok_or_else(odd)?;
    Ok(Some((length, told(&headers, body))))
}

fn named(mut left: &[u8]) -> Option<Vec<(&str, &str)>> {
    let mut headers = Vec::new();
    while let Some((&length, rest)) = left.split_first() {
        let (name, rest) = rest.split_at_checked(length.into())?;
        let (&kind, rest) = rest.split_first()?;
        let (size, rest) = match kind {
            0 | 1 => (0, rest),
            2 => (1, rest),
            3 => (2, rest),
            4 => (4, rest),
            5 | 8 => (8, rest),
            6 | 7 => {
                let (size, rest) = rest.split_first_chunk()?;
                (u16::from_be_bytes(*size).into(), rest)
            }
            9 => (16, rest),
            _ => return None,
        };
        let (value, rest) = rest.split_at_checked(size)?;
        if kind == 7 {
            headers.push((str::from_utf8(name).ok()?, str::from_utf8(value).ok()?));
        }
        left = rest;
    }
    Some(headers)
}

fn told(headers: &[(&str, &str)], body: &[u8]) -> Result<Piece> {
    let header = |name: &str| {
        let found = headers.iter().find(|(header, _)| *header == name);
        found.map(|(_, value)| *value)
    };
    if let Some(event) = header(":event-type") {
        return Ok(Piece {
            event: event.to_owned(),
            json: serde_json::from_slice(body)?,
        });
    }
    let code = header(":exception-type").or(header(":error-code"));
    let code = code.unwrap_or("an unnamed error");
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    let message = header(":error-message").or(body["message"].as_str());
    // https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ConverseStream.html#API_runtime_ConverseStream_ResponseElements
    let kind = match code {
        "throttlingException" | "serviceUnavailableException" | "internalServerException" => {
            ErrorKind::NotReady
        }
        "validationException" => ErrorKind::Invalid,
        _ => kind_of(Some(code), None),
    };
    let message = message.unwrap_or("no message");
    Err(Error::new(kind, format!("{code}: {message}")))
}
