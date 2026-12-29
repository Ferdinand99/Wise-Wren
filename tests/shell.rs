//! The side menu (vole-kit's `Shell::Sidebar`): the entries each role sees,
//! the current entry, the frame, and Wren's additions to the kit's files.

mod common;

use axum::http::{StatusCode, header};
use common::{App, Web};

/// The side menu's navigation in `body` (from `<nav class="side-nav"` to its
/// `</nav>`).
fn side_nav(body: &str) -> &str {
    let start = body
        .find(r#"<nav class="side-nav""#)
        .unwrap_or_else(|| panic!("no side menu: {body}"));
    let end = start + body[start..].find("</nav>").expect("an open side menu");
    &body[start..end]
}

/// The side-menu link to `href` (its start tag), if the menu has one.
fn side_link<'a>(nav: &'a str, href: &str) -> Option<&'a str> {
    let needle = format!(r#"<a class="side-link" href="{href}""#);
    let start = nav.find(&needle)?;
    let end = start + nav[start..].find('>')?;
    Some(&nav[start..=end])
}

/// Everybody's entries, in order.
const EVERYONE: [&str; 6] = [
    "/",
    "/updates",
    "/schedules",
    "/servers",
    "/settings/security",
    "/settings/tokens",
];

/// The administrators' entries, in order.
const ADMINS: [&str; 5] = [
    "/settings/notifications",
    "/settings/registries",
    "/settings/vigilant-vole",
    "/settings/users",
    "/settings/general",
];

#[tokio::test]
async fn each_role_sees_its_entries_in_order() {
    let app = App::new().await;
    for (name, role) in [("vera", "viewer"), ("mia", "editor"), ("ada", "admin")] {
        let mut web = Web::new(&app, name, role).await;
        let page = web.get("/").await;
        assert_eq!(page.status, StatusCode::OK, "{role}: {}", page.body);
        let nav = side_nav(&page.body);
        let admin = role == "admin";
        let shown: Vec<&str> = EVERYONE
            .iter()
            .chain(ADMINS.iter().filter(|_| admin))
            .copied()
            .collect();
        let mut last = 0;
        for href in &shown {
            let at = nav
                .find(&format!(r#"<a class="side-link" href="{href}""#))
                .unwrap_or_else(|| panic!("{role}: no {href} in {nav}"));
            assert!(at >= last, "{role}: {href} out of order");
            last = at;
        }
        for href in ADMINS {
            assert_eq!(side_link(nav, href).is_some(), admin, "{role}: {href}");
        }
        for heading in [">Connections</h2>", ">Manage</h2>"] {
            assert_eq!(nav.contains(heading), admin, "{role}: {heading}");
        }
        assert!(nav.contains(">Settings</h2>"), "{role}: {nav}");
        // The settings item of the top bar is not an entry of its own.
        assert!(side_link(nav, "/settings").is_none(), "{role}");
        // The account at the foot, with the role.
        assert!(page.body.contains(r#"class="side-account""#), "{role}");
    }
}

#[tokio::test]
async fn target_tokens_are_in_the_settings_menu() {
    let app = App::new().await;
    for (name, role) in [("mia", "editor"), ("ada", "admin")] {
        let mut web = Web::new(&app, name, role).await;
        let page = web.get("/settings/target-tokens").await;
        assert_eq!(page.status, StatusCode::OK);
        let nav = side_nav(&page.body);
        let link = side_link(nav, "/settings/target-tokens").expect("target tokens in the menu");
        assert!(link.contains(r#"aria-current="page""#));
    }
}

#[tokio::test]
async fn the_current_page_is_marked() {
    let app = App::new().await;
    let (server, _) = app.add_server("alpha").await;
    let mut ada = Web::new(&app, "ada", "admin").await;
    let server_page = format!("/servers/{server}");
    for (path, current) in [
        ("/", "/"),
        ("/updates", "/updates"),
        ("/schedules", "/schedules"),
        ("/servers", "/servers"),
        (server_page.as_str(), "/servers"),
        ("/settings/security", "/settings/security"),
        ("/settings/tokens", "/settings/tokens"),
        ("/settings/notifications", "/settings/notifications"),
        ("/settings/registries", "/settings/registries"),
        ("/settings/vigilant-vole", "/settings/vigilant-vole"),
        ("/settings/users", "/settings/users"),
        ("/settings/general", "/settings/general"),
    ] {
        let page = ada.get(path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        let nav = side_nav(&page.body);
        for href in EVERYONE.iter().chain(ADMINS.iter()) {
            let link = side_link(nav, href).unwrap();
            assert_eq!(
                link.contains(r#"aria-current="page""#),
                *href == current,
                "{path}: {link}"
            );
        }
    }
}

#[tokio::test]
async fn the_frame_has_landmarks_and_a_fold_button() {
    let app = App::new().await;
    let mut mia = Web::new(&app, "mia", "editor").await;
    let page = mia.get("/").await;
    let body = &page.body;
    assert!(body.contains(r#"<body class="has-side">"#), "{body}");
    assert!(body.contains(r##"<a class="skip" href="#main">"##));
    assert!(body.contains(r#"<main id="main""#));
    assert!(body.contains("/static/shell.css"));
    assert!(body.contains("/static/shell.js"));
    // No top bar next to the menu.
    assert!(!body.contains("settings-nav"), "{body}");
}

#[tokio::test]
async fn pages_have_a_title_with_a_picture() {
    let app = App::new().await;
    let mut ada = Web::new(&app, "ada", "admin").await;
    for (path, icon) in [
        ("/", "dashboard"),
        ("/updates", "download"),
        ("/schedules", "calendar"),
        ("/servers", "server"),
        ("/servers/new", "server"),
        ("/settings/notifications", "bell"),
        ("/settings/registries", "database"),
        ("/settings/vigilant-vole", "pulse"),
    ] {
        let page = ada.get(path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        assert!(
            page.body.contains(&format!(
                r##"<h1 class="page-title page-title-icon"><svg class="icon" aria-hidden="true"><use href="/static/icons.svg#{icon}">"##
            )),
            "{path}"
        );
    }
}

#[tokio::test]
async fn the_kits_sheets_carry_the_wrens_rose() {
    let app = App::new().await;
    let mut web = Web::anonymous(&app);
    let kit_style = vole_kit::http::assets::kit_file("style.css").unwrap();
    let kit_shell = vole_kit::http::assets::kit_file("shell.css").unwrap();
    for (path, kit, with_pages) in [
        ("/static/style.css", kit_style.data, true),
        ("/static/shell.css", kit_shell.data, false),
    ] {
        let res = web.get(path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        assert!(res.header("content-type").starts_with("text/css"), "{path}");
        assert!(
            res.body.starts_with(&*String::from_utf8_lossy(&kit)),
            "{path}"
        );
        assert!(res.body.contains("--brand: light-dark(#c01545"), "{path}");
        assert_eq!(res.body.contains(".ww-listcard"), with_pages, "{path}");
        // A browser that has the file is told so.
        let etag = res.header("etag").to_string();
        assert!(!etag.is_empty(), "{path}");
        let again = web
            .send(
                axum::http::Request::get(path)
                    .header(header::IF_NONE_MATCH, &etag)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(again.status, StatusCode::NOT_MODIFIED, "{path}");
    }
}
