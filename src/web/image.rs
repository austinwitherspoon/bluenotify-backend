//! Passes on images from the Bluesky CDN.

use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use reqwest::redirect::Policy;
use std::time::Duration;
use tracing::{info, warn};
use url::Url;

use super::AxumState;
use crate::Error;

const IMAGE_HOST: &str = "cdn.bsky.app";
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;
const IMAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// Anyone can ask us for any url, so make sure we only ever connect to the CDN
fn is_allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host_str() == Some(IMAGE_HOST)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

/// A client that only follows redirects within the CDN
///
/// Share it between requests: creating one is slow, and it keeps connections open for reuse.
pub fn image_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("BlueNotify Server")
        .timeout(IMAGE_TIMEOUT)
        .redirect(Policy::custom(|attempt| {
            if attempt.previous().len() > MAX_REDIRECTS || !is_allowed(attempt.url()) {
                attempt.error("Redirect not allowed")
            } else {
                attempt.follow()
            }
        }))
        .build()
}

/// Read the body, giving up as soon as it's larger than `limit`
async fn read_limited(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, Error> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Err("Response is too large".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[axum::debug_handler]
pub async fn proxy_post_image(
    State(AxumState { image_client, .. }): State<AxumState>,
    Path(url): Path<String>,
) -> Result<Response, StatusCode> {
    info!("Proxying image: {}", url);

    let url = Url::parse(&url).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !is_allowed(&url) {
        return Err(StatusCode::BAD_REQUEST);
    }

    let response = image_client
        .get(url)
        .send()
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if response.status() != StatusCode::OK {
        return Err(StatusCode::BAD_REQUEST);
    }

    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or(HeaderValue::from_static("image/jpeg"));
    let body = read_limited(response, MAX_IMAGE_BYTES).await.map_err(|e| {
        warn!("Error loading image: {:?}", e);
        StatusCode::BAD_REQUEST
    })?;

    let mut response = Response::new(body.into());
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};

    #[test]
    fn only_allows_the_cdn() {
        let allowed = |url: &str| is_allowed(&Url::parse(url).unwrap());
        assert!(allowed(
            "https://cdn.bsky.app/img/feed_thumbnail/plain/did:plc:a/b@jpeg"
        ));
        assert!(allowed("https://cdn.bsky.app:443/img"));
        for url in [
            "http://cdn.bsky.app/img",
            "https://cdn.bsky.app.evil.com/img",
            "https://cdn.bsky.app@evil.com/img",
            "https://user:pass@cdn.bsky.app/img",
            "https://cdn.bsky.app:8443/img",
            "https://evil.com/https://cdn.bsky.app",
            "https://127.0.0.1/img",
            "file:///etc/passwd",
        ] {
            assert!(!allowed(url), "{url}");
        }
    }

    #[tokio::test]
    async fn stops_reading_large_responses() {
        let app = Router::new().route("/", get(|| async { vec![0u8; 100_000] }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let response = reqwest::get(&url).await.unwrap();
        assert_eq!(
            read_limited(response, 100_000).await.unwrap().len(),
            100_000
        );
        let response = reqwest::get(&url).await.unwrap();
        assert!(read_limited(response, 99_999).await.is_err());
    }
}
