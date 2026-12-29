//! What makes this build Wise Wren as far as vole-kit is concerned: names,
//! cookies, token prefixes, migrations, translations, API reference, the
//! settings tabs, the webhook's words and what the shared layouts show
//! (docs/design.md §3).

use rust_embed::Embed;
use vole_kit::config::{KitConfig, KitFeatures};
use vole_kit::http::assets::StaticFile;
use vole_kit::notify::webhook::Wording;
use vole_kit::page::{NavItem, SettingsTab, Shell, Sidebar, SidebarItem, SidebarSection, Ui};
use vole_kit::settings::GeneralSettings;

/// The product's version (`CARGO_PKG_VERSION`), reported by the OpenAPI
/// document and the MCP server.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The product's name.
pub const NAME: &str = "Wise Wren";
/// `User-Agent` of outgoing requests.
pub const USER_AGENT: &str = concat!("WiseWren/", env!("CARGO_PKG_VERSION"));
/// Name of the signed session cookie.
pub const SESSION_COOKIE: &str = "ww_session";
/// Prefix of API tokens.
pub const TOKEN_PREFIX: &str = "ww_";
/// Prefix of agent tokens (one per server).
pub const AGENT_TOKEN_PREFIX: &str = "wwa_";
/// The database file in the data directory.
pub const DB_FILE: &str = "wren.sqlite";

/// Wren's own static files: icons, the web app manifest and `wren.css`.
/// The design system (stylesheet, scripts, icon sprite, fonts) is the kit's.
#[derive(Embed)]
#[folder = "static/"]
struct StaticAssets;

/// Looks up one of Wren's static files (for the kit's `/static/` handler).
pub fn static_file(path: &str) -> Option<StaticFile> {
    let file = StaticAssets::get(path)?;
    Some(StaticFile {
        sha256: file.metadata.sha256_hash(),
        data: file.data,
    })
}

pub static KIT: KitConfig = KitConfig {
    product: NAME,
    slug: "wise-wren",
    short_name: "Wren",
    session_cookie: SESSION_COOKIE,
    pending_2fa_cookie: "ww_2fa",
    token_prefix: TOKEN_PREFIX,
    other_token_prefixes: &[AGENT_TOKEN_PREFIX],
    version: VERSION,
    user_agent: USER_AGENT,
    backup_prefix: "wren-before-",
    flash_cookie: "ww_flash",
    env_prefix: "WW",
    // Agents post with their own token from anywhere, never with a cookie.
    csrf_exempt_prefixes: &["/api/v1", "/api/agent", "/mcp"],
    csrf_exempt_path: no_exempt_path,
    extra_common_passwords: &["wisewren", "wren1234"],
    migrations: &crate::db::MIGRATIONS,
    embeddable_prefixes: &[],
    static_file,
    machine_path_prefixes: &["/static/", "/api/"],
    machine_paths: &["/healthz", "/mcp"],
    browser_language_prefixes: &[],
    docs: &crate::api::DOCS,
    locales: &[
        ("en", include_str!("../locales/en.toml")),
        ("nb", include_str!("../locales/nb.toml")),
        ("ar", include_str!("../locales/ar.toml")),
        ("cs", include_str!("../locales/cs.toml")),
        ("da", include_str!("../locales/da.toml")),
        ("de", include_str!("../locales/de.toml")),
        ("es", include_str!("../locales/es.toml")),
        ("fa", include_str!("../locales/fa.toml")),
        ("fi", include_str!("../locales/fi.toml")),
        ("fr", include_str!("../locales/fr.toml")),
        ("he", include_str!("../locales/he.toml")),
        ("hu", include_str!("../locales/hu.toml")),
        ("it", include_str!("../locales/it.toml")),
        ("ja", include_str!("../locales/ja.toml")),
        ("ko", include_str!("../locales/ko.toml")),
        ("nl", include_str!("../locales/nl.toml")),
        ("pl", include_str!("../locales/pl.toml")),
        ("pt-BR", include_str!("../locales/pt-BR.toml")),
        ("pt-PT", include_str!("../locales/pt-PT.toml")),
        ("ro", include_str!("../locales/ro.toml")),
        ("ru", include_str!("../locales/ru.toml")),
        ("sv", include_str!("../locales/sv.toml")),
        ("tr", include_str!("../locales/tr.toml")),
        ("uk", include_str!("../locales/uk.toml")),
        ("zh-CN", include_str!("../locales/zh-CN.toml")),
        ("zh-TW", include_str!("../locales/zh-TW.toml")),
    ],
    ui: &Ui {
        logo: "/static/favicon.svg",
        favicon: "/static/favicon.svg",
        apple_touch_icon: "/static/apple-touch-icon.png",
        manifest: "/static/site.webmanifest",
        // The top bar's list (the kit's default frame); Wren uses the side menu
        // ([`SIDEBAR`]), which lists the same pages in sections.
        nav: &[OVERVIEW, UPDATES, SCHEDULES, SERVERS, SETTINGS],
        settings_tabs: &[
            SettingsTab::GENERAL,
            SettingsTab::USERS,
            SettingsTab::SECURITY,
            SettingsTab::TOKENS,
            crate::channels::TAB,
            crate::target_tokens::TAB,
            crate::registries::TAB,
            crate::vv_pages::TAB,
        ],
        home_url: "https://hedgerow.tools/Wise-Wren/",
    },
    // Set on the General page; `WW_PUBLIC_URL` stores it at start-up.
    public_url_setting: Some("Settings → General"),
    // "target" would clash with the kit's own {{target}} placeholder.
    webhook: Wording {
        subject: "subject",
        duration: "duration",
        url_example: "https://example.com/hooks/wren…",
    },
    token_scopes: &[crate::target_tokens::SCOPE],
    // Site name, public URL, time zone and language.
    general: Some(&GeneralSettings::CORE_ONLY),
    // The signed-in footer links the running version to its release notes.
    releases_url: Some("https://github.com/Ferdinand99/Wise-Wren/releases/tag/v{version}"),
    features: &KitFeatures {
        shell: Shell::Sidebar(&SIDEBAR),
        ..KitFeatures::DEFAULT
    },
};

/// The servers and what is going on with them (`/`).
pub const OVERVIEW: NavItem = NavItem {
    id: "overview",
    href: "/",
    label: "overview.title",
    short_label: "overview.title",
    icon: "dashboard",
};
/// The versions waiting for an approval (`/updates`).
pub const UPDATES: NavItem = NavItem {
    id: "updates",
    href: "/updates",
    label: "updates.title",
    short_label: "updates.title",
    icon: "download",
};
/// Scheduled runs and the auto windows (`/schedules`).
pub const SCHEDULES: NavItem = NavItem {
    id: "schedules",
    href: "/schedules",
    label: "schedules.title",
    short_label: "schedules.title",
    icon: "calendar",
};
/// The servers and their agents (`/servers`).
pub const SERVERS: NavItem = NavItem {
    id: "servers",
    href: "/servers",
    label: "servers.title",
    short_label: "servers.title",
    icon: "server",
};
/// The settings (`/settings`), in the top bar only: the side menu lists the
/// settings pages themselves.
pub const SETTINGS: NavItem = NavItem {
    id: "settings",
    href: "/settings",
    label: "nav.settings",
    short_label: "nav.settings",
    icon: "gear",
};

/// The side menu, in the layout of the Hedgerow web vault: Wren's pages, the
/// person's own settings, and for administrators what connects Wren to the
/// outside world and who may use it.
///
/// An entry for administrators must be a settings tab with
/// [`TabAccess::Admins`](vole_kit::page::TabAccess::Admins): the kit shows a
/// plain navigation entry to everybody and hides a tab from a user who may not
/// see it. The menu hides; each page still checks the role itself.
pub static SIDEBAR: Sidebar = Sidebar {
    switcher: None,
    sections: &[
        SidebarSection {
            heading: None,
            items: &[
                SidebarItem::Nav(&OVERVIEW),
                SidebarItem::Nav(&UPDATES),
                SidebarItem::Nav(&SCHEDULES),
                SidebarItem::Nav(&SERVERS),
            ],
        },
        SidebarSection {
            heading: Some("nav.settings"),
            items: &[
                SidebarItem::Tab(&SettingsTab::SECURITY),
                SidebarItem::Tab(&SettingsTab::TOKENS),
                SidebarItem::Tab(&crate::target_tokens::TAB),
            ],
        },
        SidebarSection {
            heading: Some("shell.connections"),
            items: &[
                SidebarItem::Tab(&crate::channels::TAB),
                SidebarItem::Tab(&crate::registries::TAB),
                SidebarItem::Tab(&crate::vv_pages::TAB),
            ],
        },
        SidebarSection {
            heading: Some("shell.manage"),
            items: &[
                SidebarItem::Tab(&SettingsTab::USERS),
                SidebarItem::Tab(&SettingsTab::GENERAL),
            ],
        },
    ],
    home: "/",
};

/// Every exempt path is a prefix above.
fn no_exempt_path(_: &str) -> bool {
    false
}

/// Installs [`KIT`]. Call it first thing at start-up, and in test set-up.
pub fn install() {
    vole_kit::config::install(&KIT);
}
