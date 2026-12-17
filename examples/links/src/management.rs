use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    routing::{get, post},
};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use spelter::{Bindings, Result};
use spelter_kubernetes::{Server, generated_key};
use subtle::ConstantTimeEq;

use crate::{
    database::{Database, Writer},
    listen, unavailable,
};

generated_key!(EditorToken, "editor", "token");

#[derive(Bindings)]
pub struct Management {
    database: Database<Writer>,
    token: EditorToken,
}

impl Server for Management {
    const SERVICE: &'static str = "management";
    const PORT: u16 = 8080;
    const READINESS: Option<&'static str> = Some(crate::READY);

    async fn serve(self) -> Result<()> {
        let router = Router::new()
            .route(
                crate::READY,
                get(|State(state): State<Arc<Management>>| async move {
                    if state.database.is_closed() {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::OK
                    }
                }),
            )
            .route("/links", post(create))
            .route("/links/{slug}", get(lookup))
            .with_state(Arc::new(self));
        listen(Self::PORT, router).await
    }
}

impl Management {
    fn authenticate(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|header| header.as_bytes().strip_prefix(b"Bearer "))
            .ok_or(StatusCode::UNAUTHORIZED)?;
        if token.is_empty() || !bool::from(token.ct_eq(self.token.expose().as_bytes())) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Link {
    slug: String,
    target: String,
}

fn validate(link: &Link) -> Result<Url, StatusCode> {
    let valid_slug = !matches!(link.slug.as_str(), "" | "ready" | "links")
        && link.slug.len() <= 64
        && link
            .slug
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'));
    let target = Url::parse(&link.target).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !valid_slug
        || !matches!(target.scheme(), "https" | "http")
        || target.host().is_none()
        || !target.username().is_empty()
        || target.password().is_some()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(target)
}

async fn create(
    State(editor): State<Arc<Management>>,
    headers: HeaderMap,
    Json(link): Json<Link>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    editor.authenticate(&headers)?;
    let target = validate(&link)?;
    let rows = editor
        .database
        .execute(
            "INSERT INTO links(slug,target) VALUES ($1,$2) ON CONFLICT DO NOTHING",
            &[&link.slug, &target.as_str()],
        )
        .await
        .map_err(unavailable)?;
    if rows == 0 {
        return Err(StatusCode::CONFLICT);
    }
    println!("link created");
    Ok((
        StatusCode::CREATED,
        Json(json!({"path":format!("/{}",link.slug)})),
    ))
}

async fn lookup(
    State(editor): State<Arc<Management>>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    editor.authenticate(&headers)?;
    let row = editor
        .database
        .query_opt(
            "SELECT target, (SELECT count(*) FROM clicks WHERE slug=$1) FROM links WHERE slug=$1",
            &[&slug],
        )
        .await
        .map_err(unavailable)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(
        json!({"slug":slug,"target":row.get::<_,String>(0),"clicks":row.get::<_,i64>(1)}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_codes_cannot_shadow_routes_or_redirect_to_non_web_urls() {
        let valid = |slug: &str, target: &str| {
            validate(&Link {
                slug: slug.into(),
                target: target.into(),
            })
            .is_ok()
        };
        assert!(valid("go-1", "https://example.org/docs"));
        for slug in ["ready", "links", "", "a/b", "a?b"] {
            assert!(!valid(slug, "https://example.org"));
        }
        for target in [
            "file:///tmp/links",
            "javascript:alert(1)",
            "https://user:pass@example.org",
        ] {
            assert!(!valid("docs", target));
        }
    }
}
