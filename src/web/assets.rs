use axum::http::{header, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "web/dist/"]
pub struct WebAssets;

pub async fn static_handler(uri: Uri) -> Response {
    let raw_path = uri.path().trim_start_matches('/');
    let target = if raw_path.is_empty() {
        "index.html"
    } else {
        raw_path
    };

    if let Some(file) = WebAssets::get(target) {
        let mime = mime_guess::from_path(target).first_or_octet_stream();
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, mime.as_ref())],
            file.data.into_owned(),
        )
            .into_response();
    }

    if let Some(index) = WebAssets::get("index.html") {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            index.data.into_owned(),
        )
            .into_response();
    }

    (
        StatusCode::SERVICE_UNAVAILABLE,
        Html(
            r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Tchelvis Web UI Not Built</title></head>
<body style="font-family: system-ui, sans-serif; padding: 2rem; background: #111; color: #eee;">
  <h1>Tchelvis Web UI assets are missing</h1>
  <p><code>web/dist/index.html</code> was not found in this build.</p>
  <p>Build the frontend assets and rebuild Tchelvis:</p>
  <pre>cd web &amp;&amp; npm install &amp;&amp; npm run build</pre>
</body>
</html>"#,
        ),
    )
        .into_response()
}
