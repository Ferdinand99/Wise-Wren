//! Wren's touches on the kit's design system, served in place of two of the
//! kit's files.
//!
//! vole-kit's design system (`/static/style.css`, and `/static/shell.css` for
//! the side menu) paints the family's colour and has no setting for a
//! product's own. The kit serves its files before the product's, so these
//! routes answer the same paths with the kit's file followed by Wren's:
//!
//! - `style.css` gets `static/wren-brand.css` (the brand tokens in the wren's
//!   rose, on every page the kit draws as well as Wren's own) and
//!   `static/wren.css` (Wren's classes, so every page has them, however it
//!   was reached: a boosted page change does not load a page's own `<head>`).
//! - `shell.css` gets `static/wren-brand.css`.
//!
//! The answer is the kit's bytes plus Wren's, so its `ETag` is made from all
//! the files' hashes. A browser asks every time and gets `304` when nothing
//! changed, so a new release is never shown with the old colours.

use std::sync::OnceLock;

use axum::Router;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use vole_kit::http::assets::kit_file;

/// One of the kit's files with Wren's addition, and the tag of the whole.
struct Joined {
    body: Vec<u8>,
    etag: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The kit's `name` followed by Wren's `additions`, in order; `None` if one
/// is missing.
fn join(name: &str, additions: &[&str]) -> Option<Joined> {
    let kit = kit_file(name)?;
    let mut body = kit.data.into_owned();
    let mut tag = hex(&kit.sha256[..8]);
    for addition in additions {
        let own = crate::product::static_file(addition)?;
        body.extend_from_slice(b"\n");
        body.extend_from_slice(&own.data);
        tag.push_str(&hex(&own.sha256[..8]));
    }
    Some(Joined {
        body,
        etag: format!("\"{tag}\""),
    })
}

fn respond(
    cell: &'static OnceLock<Option<Joined>>,
    name: &str,
    additions: &[&str],
    headers: &HeaderMap,
) -> Response {
    let Some(file) = cell.get_or_init(|| join(name, additions)).as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let not_modified = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == file.etag));
    let mut response = if not_modified {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (
            [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
            file.body.clone(),
        )
            .into_response()
    };
    let h = response.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(v) = HeaderValue::from_str(&file.etag) {
        h.insert(header::ETAG, v);
    }
    response
}

const STYLE_ADDITIONS: &[&str] = &["wren-brand.css", "wren.css"];
const SHELL_ADDITIONS: &[&str] = &["wren-brand.css"];

static STYLE: OnceLock<Option<Joined>> = OnceLock::new();
static SHELL: OnceLock<Option<Joined>> = OnceLock::new();

/// `GET /static/style.css` and `/static/shell.css`, with Wren's additions.
/// Public, like the rest of `/static/`.
pub fn routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route(
            "/static/style.css",
            get(|h: HeaderMap| async move { respond(&STYLE, "style.css", STYLE_ADDITIONS, &h) }),
        )
        .route(
            "/static/shell.css",
            get(|h: HeaderMap| async move { respond(&SHELL, "shell.css", SHELL_ADDITIONS, &h) }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_joined_file_has_all_its_parts() {
        for (name, additions) in [
            ("style.css", STYLE_ADDITIONS),
            ("shell.css", SHELL_ADDITIONS),
        ] {
            let joined = join(name, additions).expect(name);
            let kit = kit_file(name).unwrap();
            assert!(joined.body.starts_with(&kit.data), "{name}");
            let mut at = kit.data.len();
            for addition in additions {
                let own = crate::product::static_file(addition).unwrap();
                let found = joined.body[at..]
                    .windows(own.data.len())
                    .position(|w| w == &*own.data)
                    .unwrap_or_else(|| panic!("{name}: no {addition}"));
                at += found + own.data.len();
            }
            assert_eq!(at, joined.body.len(), "{name}");
        }
    }
}
