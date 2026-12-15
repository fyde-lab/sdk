mod driver;
pub(crate) mod engine;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;

use super::cookies::Cookie;
use crate::Result;

/// Drives a real, embedded webview (see [`engine`]) so a scraper
/// script can get past a site a plain `fyde.http` request can't: a
/// client-rendered SPA with no plain-HTML fallback (e.g. `scaleway`'s
/// invoices table — see the `scripts` repo's `CLAUDE.md`), or a
/// WAF/bot-detection challenge (Datadome, etc. — see `boursorama`/`edf`)
/// that only passes when real JS actually runs. Exposed to Lua as
/// `fyde.browser` (see `host::browser`), with the operations a login flow
/// needs: `open`/`wait_for`/`fill`/`click`/`html`/`download`.
///
/// Trait methods take `&self` (not `&mut self`) so implementations can be
/// shared behind `Arc<dyn Service>`, matching every other domain here —
/// even though, unlike those, there's only ever one real implementation
/// ([`driver::BrowserDriver`]): the trait exists so `host::browser`'s own
/// tests can run against a [`MockService`] instead of a real window, the
/// same way `host::documents`'s tests mock `documents::Service` (see the
/// sdk `CLAUDE.md`'s mockall testing convention).
///
/// Unlike `session`/`cookies`, there's no swappable storage backend, and the
/// only persisted state is cookies, which go through the `cookies`
/// sub-domain (see [`init`]/[`Service::cookies`]) rather than any storage of
/// this module's own — a fresh [`driver::BrowserDriver`] is built
/// per scraper run (see `service.rs::run_script`), lives only for that
/// run, and has its window and webview closed once the run's
/// `Arc<dyn Service>` is dropped — see `driver::BrowserDriver`'s `Drop`
/// impl. Each run's webview is incognito with a data store of its own, so
/// concurrent runs never share cookies, storage or cache.
///
/// The driver holds every rule (allowed navigations, popups and downloads,
/// the JS it runs, the cookies it keeps); the [`engine::WebviewEngine`] the
/// caller passed (`ClientConfig::browser_engine`) only hosts webviews:
/// `fyde-browser-wry` on desktop, the app's native webview on mobile. A real
/// webview needs a live window-system connection (X11/Wayland on Linux)
/// that a headless server or CI runner may simply not have — see [`init`]/
/// `driver::BrowserDriver::with_session` for why that's deferred to first
/// use rather than failing every scraper run that never touches
/// `fyde.browser`.
#[cfg_attr(test, automock)]
#[async_trait]
pub(super) trait Service: Send + Sync {
    /// Starts loading `url` in the embedded webview. Doesn't wait for the
    /// page to finish loading — a script is expected to follow up with
    /// [`Service::wait_for`] for whatever element it actually needs, the
    /// same way a real browser's navigation and rendering race a script's
    /// own next step anyway.
    async fn open(&self, url: &str) -> Result<()>;

    /// Blocks until `selector` matches an element in the current page via
    /// `document.querySelector` (checked by polling inside the webview's
    /// own JS engine, not by polling from Rust — see
    /// `driver::wait_for_script`), or until `timeout` elapses.
    async fn wait_for(&self, selector: &str, timeout: Duration) -> Result<()>;

    /// Sets the value of the first element matched by `selector` and
    /// dispatches `input`/`change` events on it, the way a real keystroke
    /// would — so a framework that only reacts to those events, rather
    /// than reading `.value` directly, still sees the change.
    async fn fill(&self, selector: &str, value: &str) -> Result<()>;

    /// Clicks the first element matched by `selector` via its DOM `.click()`
    /// method — the standard way to simulate a click on a button, link, or
    /// checkbox without a real pointer/window-system event, and doesn't
    /// assume the target is a `<form>` or wait for any resulting
    /// navigation/fetch to finish. The only way a script submits a form
    /// here — there's deliberately no in-page-`fetch()` submit path, since
    /// that would bypass the page's own submit handling and break any
    /// bot-mitigation/fingerprinting script hooked onto a real submit event.
    async fn click(&self, selector: &str) -> Result<()>;

    /// Returns the current page's full `document.documentElement.outerHTML`
    /// — the one way a script (or a developer debugging one) can see what
    /// the webview actually rendered, since every other method here only
    /// reports a selector match/mismatch, never the markup itself.
    async fn html(&self) -> Result<String>;

    /// Clicks the first element matched by `selector`, the same way
    /// [`Service::click`] does, but for a button/link whose handler doesn't
    /// change the page at all — instead it triggers the webview engine's own
    /// native file-download machinery (a `window.open()`/popup whose
    /// response carries `Content-Disposition: attachment`, or an anchor with
    /// a `download` attribute), which neither [`Service::wait_for`] nor
    /// [`Service::html`] can ever observe since nothing in the DOM changes
    /// (confirmed live against `cesu.urssaf.fr`'s "Bulletin de salaire"
    /// buttons — see the `scripts` repo's `scrapers/cesu/script.lua` header
    /// comment). Cancels that native download as soon as it starts, before
    /// anything is written to disk, and instead fetches its URL from inside
    /// the page (same cookies, and the page's own `blob:` URLs) — see
    /// `driver::fetch_script` — returning the bytes once they're in
    /// memory (or failing once `timeout` elapses). Only one `download` call may be
    /// in flight at a time per driver (matching every scraper script's own
    /// single-threaded, one-step-at-a-time use of `fyde.browser`).
    async fn download(&self, selector: &str, timeout: Duration) -> Result<Vec<u8>>;

    /// Returns every cookie the webview currently holds for a host in
    /// `allowed_domains`, as [`Cookie`]s the `cookies` sub-domain can persist
    /// — the counterpart of the saved cookies [`init`] seeds it with, so a
    /// browser-driven login survives across runs the same way a `fyde.http`
    /// one does. Whether each was a domain or host-only cookie is lost
    /// (they're restored as domain cookies — see
    /// `driver::to_webview_cookie` for why). Empty, without ever starting
    /// the webview, if this run never used it.
    async fn cookies(&self) -> Result<Vec<Cookie>>;

    /// Closes the webview before the run ends and returns the cookies it
    /// held for a host in `allowed_domains`, each scoped to its domain
    /// (`Domain=`), for `fyde.http` to carry on with: a script logs in
    /// through the browser, then lists and downloads over plain HTTP in the
    /// same run. Every later call fails (none reopens a webview), and
    /// [`Service::cookies`] is then empty: the caller now owns them. Empty,
    /// without ever starting the webview, if this run never used it; an
    /// error if its window was already closed by the user, whose cookies
    /// went with it.
    async fn close(&self) -> Result<Vec<Cookie>>;
}

/// Builds the real browser service. Never fails on its own —
/// creating the actual window/webview is deferred to first use (see
/// `driver::BrowserDriver::with_session`), so a scraper run that never
/// calls into `fyde.browser` never pays the cost, or the risk, of touching
/// a display at all. `allowed_domains` is the same list `host::install`
/// enforces on `fyde.browser:open`'s own URL — here it also bounds every
/// navigation the webview makes on its own afterwards (a link click, a form
/// submit that does a real navigation, a JS `location` change, a `target`
/// attribute or `window.open` popup), via the [`engine::WebviewHandler`] the
/// driver hands its engine.
///
/// `visible` toggles whether the window this run's webview is embedded in
/// is actually shown, so a scraper run only pops up a real window when a
/// caller explicitly asks to watch (or manually intervene in) its
/// browser-driven flow.
///
/// `cookies` (this scraper's saved cookie jar, see the `cookies`
/// sub-domain) is loaded into the webview as soon as it starts, before
/// anything navigates — see [`Service::cookies`] for the way back out.
///
/// Without an `engine`, every `fyde.browser` call fails with
/// [`ErrorKind::Browser`](crate::ErrorKind::Browser).
pub(super) fn init(
    engine: Option<Arc<dyn engine::WebviewEngine>>,
    allowed_domains: Arc<Vec<String>>,
    visible: bool,
    cookies: Vec<Cookie>,
) -> Arc<dyn Service> {
    Arc::new(driver::BrowserDriver::new(
        engine.unwrap_or_else(|| Arc::new(engine::Unavailable)),
        allowed_domains,
        visible,
        cookies,
    ))
}
