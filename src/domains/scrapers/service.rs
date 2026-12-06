use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mlua::{Function, Lua, LuaSerdeExt as _, StdLib, Table};
use serde_json::{Value, json};
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::domains::documents::{AttributeModel, ModelHold, Service as DocumentsService};
use crate::domains::scripts::InstalledScript;
use crate::{ErrorContext as _, ErrorKind, Result};

use super::browser::engine::WebviewEngine;
use super::cookies::{Cookie, Service as CookiesService};
use super::host::{self, HostConfig};
use super::models::RunOptions;
use super::reports::{Recorder, ReportedScript, RunTracker, Service as ReportsService};
use super::session::Service as SessionService;
use super::stop::{self, StopSignal};
use super::{
    OnScraperProgress, OnScraperQuestion, ProgressEvent, ProgressStep, ScraperRun, Service,
};

/// The `browser_emulation`/`follow_redirects` an installed script runs
/// with. Each scraper's `manifest.json` (in `../scripts`, as
/// `wreq_emulation`) chooses these for a dev run, but a published script
/// doesn't carry them, so an installed one gets what 110 of the 112 manifests
/// choose — browser headers, and redirects followed. (`ameli` and `cesu` opt out of emulation, so they
/// won't behave as in a dev run until scripts publish these flags too.)
const INSTALLED_BROWSER_EMULATION: bool = true;
const INSTALLED_FOLLOW_REDIRECTS: bool = true;

/// How many scraper runs may go on at once, across every scraper. Each one
/// holds a Lua VM (up to [`LUA_MEMORY_BYTES`]), response bodies (up to
/// `host::MAX_BODY_BYTES` each) and possibly a webview: unbounded, a few
/// sources connected at once could exhaust a phone's memory. Further runs
/// wait for a slot, and can be stopped while they wait.
const MAX_CONCURRENT_RUNS: usize = 3;

/// The memory limit of each run's Lua VM. Scrapers keep little in Lua
/// (parsing happens host-side); a body bigger than this can't become a Lua
/// string anyway, so `host::MAX_BODY_BYTES` stays below it.
const LUA_MEMORY_BYTES: usize = 25 * 1024 * 1024;

/// The default [`Service`] implementation, running scripts in a fresh
/// `mlua::Lua` VM per call, delegating session/cookie persistence to
/// injected [`SessionService`]/[`CookiesService`] implementations, each
/// run's report (how it went and its debug log) to an injected
/// [`ReportsService`], and document uploads to an injected
/// [`DocumentsService`].
///
/// Runs share nothing but these injected services, so any number can run
/// at once — except two under the same name, which would load the same
/// session and cookies and then overwrite each other's saves (a failed run
/// even deleting the cookies a successful one just saved): `running`
/// serializes those, see [`ScrapersClient::lock_name`].
///
/// `stops` holds the stop signal of every name with a run going on or
/// waiting for its turn, for [`Service::stop`]: see
/// [`ScrapersClient::register_stop`].
pub(super) struct ScrapersClient {
    cookies: Arc<dyn CookiesService>,
    session: Arc<dyn SessionService>,
    reports: Arc<dyn ReportsService>,
    documents: Arc<dyn DocumentsService>,
    /// What `documents` reads saved documents' attributes with: loaded and
    /// held by each run while it sets up (see [`ScrapersClient::set_up`]).
    attribute_model: Option<Arc<dyn AttributeModel>>,
    on_progress: Option<OnScraperProgress>,
    on_question: Option<OnScraperQuestion>,
    /// What each run's `fyde.browser` webview runs on (see `browser::init`).
    browser_engine: Option<Arc<dyn WebviewEngine>>,
    running: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// One permit per run going on (see [`MAX_CONCURRENT_RUNS`]).
    slots: Arc<tokio::sync::Semaphore>,
    stops: StopRegistry,
    next_stop_id: AtomicU64,
}

/// Every name with a run registered (see [`ScrapersClient::register_stop`]),
/// with the stop signal its runs share.
type StopRegistry = Arc<Mutex<HashMap<String, NameStops>>>;

struct NameStops {
    /// Tells this entry apart from a later one under the same name, so a
    /// registration outliving a [`Service::stop`] doesn't touch the next.
    id: u64,
    signal: StopSignal,
    /// How many [`StopRegistration`]s point at this entry.
    runs: usize,
}

impl ScrapersClient {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        cookies: Arc<dyn CookiesService>,
        session: Arc<dyn SessionService>,
        reports: Arc<dyn ReportsService>,
        documents: Arc<dyn DocumentsService>,
        on_progress: Option<OnScraperProgress>,
        on_question: Option<OnScraperQuestion>,
        attribute_model: Option<Arc<dyn AttributeModel>>,
        browser_engine: Option<Arc<dyn WebviewEngine>>,
    ) -> Self {
        Self {
            cookies,
            session,
            reports,
            documents,
            attribute_model,
            on_progress,
            on_question,
            browser_engine,
            running: Arc::new(Mutex::new(HashMap::new())),
            slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_RUNS)),
            stops: Arc::new(Mutex::new(HashMap::new())),
            next_stop_id: AtomicU64::new(0),
        }
    }

    /// Registers a run under `name` for [`Service::stop`], sharing the stop
    /// signal of the runs already registered under it, until the returned
    /// registration drops. Taken before the run waits for its turn, so a
    /// run still waiting can be stopped too.
    fn register_stop(&self, name: &str) -> StopRegistration {
        let mut stops = self.stops.lock().unwrap_or_else(|p| p.into_inner());
        let entry = stops.entry(name.to_string()).or_insert_with(|| NameStops {
            id: self.next_stop_id.fetch_add(1, Ordering::Relaxed),
            signal: StopSignal::new(),
            runs: 0,
        });
        entry.runs += 1;
        StopRegistration {
            stops: self.stops.clone(),
            name: name.to_string(),
            id: entry.id,
            signal: entry.signal.clone(),
        }
    }

    /// Waits until no other run holds `name`, then holds it until the
    /// returned guard drops — across the whole load, run and save of
    /// `Service::run`, so a waiting run starts from what the previous one
    /// saved. Runs under different names never wait on each other. The
    /// guard is `'static` so it can travel into the run's blocking job: see
    /// `Service::run` for why.
    async fn lock_name(&self, name: &str) -> NameGuard {
        let lock = self
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(name.to_string())
            .or_default()
            .clone();
        let guard = lock.clone().lock_owned().await;
        NameGuard {
            running: self.running.clone(),
            name: name.to_string(),
            lock,
            _guard: Some(guard),
        }
    }
}

/// A run's entry in [`ScrapersClient::stops`]: see
/// [`ScrapersClient::register_stop`]. Dropping it forgets the name once no
/// run is registered under it any more.
struct StopRegistration {
    stops: StopRegistry,
    name: String,
    id: u64,
    signal: StopSignal,
}

impl Drop for StopRegistration {
    fn drop(&mut self) {
        let mut stops = self.stops.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = stops.get_mut(&self.name)
            && entry.id == self.id
        {
            entry.runs -= 1;
            if entry.runs == 0 {
                stops.remove(&self.name);
            }
        }
    }
}

/// Held by a run for as long as it owns its name — see
/// [`ScrapersClient::lock_name`]. Dropping it lets the next run under that
/// name start, and forgets the name once no run holds or awaits it.
struct NameGuard {
    running: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    name: String,
    lock: Arc<tokio::sync::Mutex<()>>,
    _guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for NameGuard {
    fn drop(&mut self) {
        self._guard.take();
        let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        // Two references left: the map's and this guard's own, so no other
        // run holds or waits for this name.
        if Arc::strong_count(&self.lock) == 2 {
            running.remove(&self.name);
        }
    }
}

#[async_trait]
impl Service for ScrapersClient {
    fn stop(&self, name: &str) -> bool {
        // Removed rather than flagged: the runs registered so far keep the
        // signal they hold, while one started from now on gets a fresh one.
        let removed = self
            .stops
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(name);
        match removed {
            Some(entry) => {
                entry.signal.stop();
                true
            }
            None => false,
        }
    }

    async fn last_runs(&self) -> Result<Vec<ScraperRun>> {
        self.reports
            .last_runs()
            .await
            .context("failed to read the scrapers' latest runs")
    }

    async fn run_installed(&self, installed: &InstalledScript) -> Result<()> {
        let script = installed.script();
        let installation_id = installed.installation_id();
        let parameters = serde_json::to_value(installed.parameters()).with_context(|| {
            format!("failed to encode parameters of installation {installation_id}")
        })?;
        self.run_filing_in(
            &installation_id.to_string(),
            script.script(),
            parameters,
            RunOptions {
                debug_http_dump: false,
                browser_emulation: INSTALLED_BROWSER_EMULATION,
                follow_redirects: INSTALLED_FOLLOW_REDIRECTS,
                allowed_domains: script.allowed_domains().to_vec(),
                browser_visible: false,
            },
            installed.folder_id(),
            Some(ReportedScript {
                id: script.id(),
                version: script.version(),
            }),
        )
        .await
    }

    async fn run(
        &self,
        name: &str,
        script: &str,
        parameters: Value,
        debug_http_dump: bool,
        browser_emulation: bool,
        follow_redirects: bool,
        allowed_domains: Vec<String>,
        browser_visible: bool,
    ) -> Result<()> {
        self.run_filing_in(
            name,
            script,
            parameters,
            RunOptions {
                debug_http_dump,
                browser_emulation,
                follow_redirects,
                allowed_domains,
                browser_visible,
            },
            None,
            None,
        )
        .await
    }
}

/// What a run's setup (see [`ScrapersClient::set_up`]) leaves it with.
struct Setup {
    /// Keeps the attribute model loaded until the run is over.
    _attribute_model: Option<ModelHold>,
    /// Why loading the attribute model failed, if it did.
    attribute_model_error: Option<String>,
}

impl ScrapersClient {
    /// Sets the run under `name` up before its script starts, as the
    /// [`ProgressStep::SettingUp`] step it announces first: loads the model
    /// documents' attributes are read with (downloading it first if
    /// needed), holding it until the returned [`Setup`] drops. Failing to
    /// load it doesn't fail the run (its uploads then try again, or are
    /// saved without attributes): only `signal` stopping it does. The step
    /// is announced through `on_progress`, the run's own progress callback.
    async fn set_up(
        &self,
        name: &str,
        signal: &StopSignal,
        on_progress: &OnScraperProgress,
    ) -> Result<Setup> {
        on_progress(
            name,
            ProgressEvent::Step {
                step: ProgressStep::SettingUp,
            },
        );

        let Some(model) = &self.attribute_model else {
            return Ok(Setup {
                _attribute_model: None,
                attribute_model_error: None,
            });
        };
        let hold = model.hold();
        let loaded = tokio::select! {
            biased;
            () = signal.stopped() => return Err(stop::stopped()),
            loaded = model.load() => loaded,
        };
        let attribute_model_error = loaded.err().map(|err| {
            tracing::warn!(
                target: "fyde::scrapers",
                scraper = %name,
                code = ?err.code(),
                "failed to load the attribute model while setting the run up, \
                 its documents will try again: {err}"
            );
            err.to_string()
        });
        Ok(Setup {
            _attribute_model: Some(hold),
            attribute_model_error,
        })
    }

    /// [`Service::run`], filing every document the script saves within
    /// `folder_id` (`None`: anywhere, with the documents each one is the
    /// closest to; see [`DocumentsService::upload`]). `reported` is the
    /// script its report says ran, if known.
    async fn run_filing_in(
        &self,
        name: &str,
        script: &str,
        parameters: Value,
        options: RunOptions,
        folder_id: Option<Uuid>,
        reported: Option<ReportedScript>,
    ) -> Result<()> {
        let stop_registration = self.register_stop(name);
        let signal = stop_registration.signal.clone();
        // Stopped while waiting for its turn: nothing was loaded, so there's
        // nothing to save either.
        let name_guard = tokio::select! {
            biased;
            () = signal.stopped() => return Err(stop::stopped()),
            guard = self.lock_name(name) => guard,
        };
        // Its report is opened once the name is this run's, so it starts
        // after the one of a run queued ahead of it. Stopped before this, it
        // leaves none: the run it waited on shares its stop signal, so ends
        // as stopped too.
        let tracker = self
            .reports
            .start(name, reported)
            .await
            .with_context(|| format!("failed to start a run of scraper {name:?}"))?;
        let result = self
            .run_holding_name(
                name,
                script,
                parameters,
                options,
                folder_id,
                (name_guard, stop_registration),
                &tracker,
            )
            .await;
        // However the run ended, its report says how: completed here rather
        // than within it so every early return is on record too. Failing to
        // save it doesn't change how the run ended.
        if let Err(err) = self.reports.finish(tracker, &result).await {
            tracing::warn!(target: "fyde::scrapers", scraper = %name, "{err}");
        }
        result
    }

    /// The rest of [`Self::run_filing_in`], once the run holds `name`:
    /// waits for a slot, loads the scraper's state, runs the script and
    /// saves its state back, recording its log and progress in `tracker`.
    #[allow(clippy::too_many_arguments)]
    async fn run_holding_name(
        &self,
        name: &str,
        script: &str,
        parameters: Value,
        options: RunOptions,
        folder_id: Option<Uuid>,
        (name_guard, stop_registration): (NameGuard, StopRegistration),
        tracker: &RunTracker,
    ) -> Result<()> {
        let signal = stop_registration.signal.clone();
        // Taken once the name is this run's, so a run queued behind another
        // of the same scraper never sits on a slot it can't use yet.
        let slot = tokio::select! {
            biased;
            () = signal.stopped() => return Err(stop::stopped()),
            slot = self.slots.clone().acquire_owned() => slot
                .map_err(|_| ErrorKind::Io(std::io::Error::other("the scraper run slots are closed")))
                .context("failed to wait for a scraper run slot")?,
        };
        let recorder = tracker.recorder();
        let progress = tracker.progress();
        let on_progress: OnScraperProgress = {
            let progress = progress.clone();
            let forward = self.on_progress.clone();
            Arc::new(move |name: &str, event: ProgressEvent| {
                progress.record(&event);
                if let Some(forward) = &forward {
                    forward(name, event);
                }
            })
        };
        let on_document_saved: Arc<dyn Fn() + Send + Sync> =
            Arc::new(move || progress.document_saved());

        // Held until the run is over, so its uploads never wait for the
        // model again. Stopped while setting up: nothing loaded nor saved.
        recorder.record(
            "progress",
            json!({ "kind": "step", "step": ProgressStep::SettingUp.as_str() }),
        );
        let setup = self.set_up(name, &signal, &on_progress).await?;
        if let Some(message) = &setup.attribute_model_error {
            recorder.record(
                "error",
                json!({ "action": "setup.attribute_model", "message": message }),
            );
        }

        let cookies = self
            .cookies
            .load(name)
            .await
            .with_context(|| format!("failed to load cookies for scraper {name:?}"))?;
        let session_data = self
            .session
            .load(name)
            .await
            .with_context(|| format!("failed to load session for scraper {name:?}"))?;

        let job = ScraperJob {
            name: name.to_string(),
            script: script.to_string(),
            parameters,
            session_data,
            cookies,
            documents: self.documents.clone(),
            on_progress,
            on_document_saved,
            on_question: self.on_question.clone(),
            browser_engine: self.browser_engine.clone(),
            recorder,
            runtime: Handle::current(),
            stop: signal.clone(),
            options,
            folder_id,
        };

        // The guards ride along with the job and come back with its result:
        // if this future is dropped mid-run, the blocking job (which only a
        // `stop` can cut short) keeps the name until the script has really
        // stopped, so no other run of it starts alongside, and can still be
        // stopped. Otherwise they're held here through the saves below.
        let (_name_guard, _stop_registration, _slot, _setup, outcome) =
            tokio::task::spawn_blocking(move || {
                let outcome = run_script(job);
                (name_guard, stop_registration, slot, setup, outcome)
            })
            .await
            .with_context(|| format!("scraper {name:?} task panicked"))?;
        let (session_data, cookies, run_result) = outcome?;

        // However the script ended once stopped (the stop itself, or another
        // error a script that caught it ran into next), it ends as stopped;
        // a script that finished despite the stop keeps its success.
        let stopped = run_result.is_err() && signal.is_stopped();
        let run_result = if stopped {
            Err(stop::stopped())
        } else {
            run_result
        };

        self.session
            .save(name, session_data)
            .await
            .with_context(|| format!("failed to save session for scraper {name:?}"))?;
        let cookies = if run_result.is_ok() || stopped {
            cookies
        } else {
            Vec::new()
        };
        self.cookies
            .save(name, cookies)
            .await
            .with_context(|| format!("failed to save cookies for scraper {name:?}"))?;

        run_result
    }
}

/// Everything the blocking half of a scraper run (see [`run_script`])
/// needs, moved onto its blocking thread in one piece.
struct ScraperJob {
    name: String,
    script: String,
    parameters: Value,
    session_data: Value,
    cookies: Vec<Cookie>,
    documents: Arc<dyn DocumentsService>,
    on_progress: OnScraperProgress,
    on_document_saved: Arc<dyn Fn() + Send + Sync>,
    on_question: Option<OnScraperQuestion>,
    browser_engine: Option<Arc<dyn WebviewEngine>>,
    recorder: Arc<Recorder>,
    runtime: Handle,
    stop: StopSignal,
    options: RunOptions,
    folder_id: Option<Uuid>,
}

/// Runs the whole blocking, synchronous half of a scraper run: builds a
/// fresh Lua VM, installs the `fyde` host table (see `host::install`),
/// evaluates `script` and calls its `run(parameters)` entrypoint, then reads
/// back `fyde.session`'s final contents and every cookie picked up this run
/// — regardless of whether the script's `run` succeeded or failed. The
/// caller is responsible for persisting the returned session data/cookies
/// (cookies only when `run_result` is `Ok`, see `Service::run`) and for
/// propagating `run_result`.
fn run_script(job: ScraperJob) -> Result<(Value, Vec<Cookie>, Result<()>)> {
    let ScraperJob {
        name,
        script,
        parameters,
        session_data,
        cookies,
        documents,
        on_progress,
        on_document_saved,
        on_question,
        browser_engine,
        recorder,
        runtime,
        stop,
        options,
        folder_id,
    } = job;

    // Bound to this run's name, so the caller can tell its events and
    // questions apart from those of any other run going on at the same time.
    let on_progress: Arc<dyn Fn(ProgressEvent) + Send + Sync> = {
        let name = name.clone();
        Arc::new(move |event| on_progress(&name, event))
    };
    let on_question = on_question.map(|callback| -> Arc<dyn Fn(String) -> String + Send + Sync> {
        let name = name.clone();
        Arc::new(move |question| callback(&name, question))
    });

    let lua = sandboxed_lua(stop.clone()).context("building sandboxed lua vm")?;
    // Built fresh per run, same as the Lua VM itself: the window and webview
    // it lazily opens on the shared browser thread (see
    // `browser::driver::BrowserDriver`) live only as long as
    // this run does, closed via its `Drop` impl once every `Arc` clone
    // (`host::install`'s for `fyde.browser`'s closures, and this function's
    // own for reading its cookies back below) goes out of scope at the end
    // of this function. Its only state carried across runs is cookies,
    // seeded here from the same saved jar `fyde.http` gets.
    let browser = super::browser::init(
        browser_engine,
        Arc::new(options.allowed_domains.clone()),
        options.browser_visible,
        cookies.clone(),
    );
    let browser_for_cookies = browser.clone();
    let cookies_runtime = runtime.clone();
    let cookies_recorder = recorder.clone();
    let installed = host::install(
        &lua,
        HostConfig {
            scraper_name: name.clone(),
            session_data,
            cookies,
            documents,
            browser,
            on_progress: Some(on_progress),
            on_document_saved: Some(on_document_saved),
            on_question,
            recorder,
            runtime,
            stop,
            options,
            folder_id,
        },
    )
    .context("installing host functions into the Lua VM")?;

    let run_result = evaluate_and_run(&lua, &name, &script, parameters);

    let (session_data, http_cookies) = installed
        .drain(&lua)
        .context("reading back session data and cookies after the scraper run")?;

    // A failure here only costs the next run its browser session, so it's
    // recorded rather than allowed to fail a run that otherwise succeeded.
    let browser_cookies = cookies_runtime
        .block_on(browser_for_cookies.cookies())
        .unwrap_or_else(|err| {
            cookies_recorder.record(
                "error",
                json!({ "action": "browser.cookies", "message": err.to_string() }),
            );
            Vec::new()
        });

    Ok((
        session_data,
        merge_cookies(http_cookies, browser_cookies),
        run_result,
    ))
}

/// Combines the cookies `fyde.http` and `fyde.browser` each ended the run
/// with into the one jar the `cookies` sub-domain saves. Both started from
/// the same saved jar, so the same cookie (same origin and name) can come
/// back from both; the browser's copy wins, since a browser-driven step is
/// what a script falls back on when plain HTTP isn't enough, making it the
/// more likely of the two to hold the live session.
fn merge_cookies(http_cookies: Vec<Cookie>, browser_cookies: Vec<Cookie>) -> Vec<Cookie> {
    fn key(cookie: &Cookie) -> (&str, &str) {
        let name = cookie
            .set_cookie
            .split(['=', ';'])
            .next()
            .unwrap_or("")
            .trim();
        (cookie.origin.as_str(), name)
    }

    let from_browser: std::collections::HashSet<(&str, &str)> =
        browser_cookies.iter().map(key).collect();
    let mut merged: Vec<Cookie> = http_cookies
        .iter()
        .filter(|cookie| !from_browser.contains(&key(cookie)))
        .cloned()
        .collect();
    merged.extend(browser_cookies.iter().cloned());
    merged
}

/// Builds a fully sandboxed Lua VM for running a scraper script: only the
/// side-effect-free `table`/`string`/`math`/`utf8` subset of the standard
/// library is loaded — no `io`, `os`, `package` (so no `require`), `debug`,
/// or native-code loaders — so a script has no path to the filesystem, OS
/// environment, subprocesses, dynamic library loading, or raw sockets. The
/// only network access a script gets is through the `fyde.http`/
/// `fyde.browser` host functions `host::install` wires into the `fyde`
/// global table below — there is no other way out of this VM. `utf8` is kept
/// because `didaxis.lua` calls `utf8.len`.
///
/// See [`crate::tools::sandbox::new_vm`] for the globals it strips on top of that
/// and the limits it enforces, so a script that loops forever or allocates
/// without bound fails on its own instead of hanging or crashing the host.
/// The memory limit leaves room for the documents a script downloads, which
/// live on the VM's heap as Lua strings until `fyde.save_document` takes
/// them; the instruction budget only counts Lua code actually executing, not
/// time spent blocked in host functions (network calls, `fyde.input.ask`).
/// `stop` interrupts the script's Lua code once set (the host functions check
/// it themselves, see `host::HostConfig::stop`).
fn sandboxed_lua(stop: StopSignal) -> Result<Lua> {
    crate::tools::sandbox::new_vm(
        StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8,
        crate::tools::sandbox::Limits {
            memory_bytes: LUA_MEMORY_BYTES,
            max_instructions: 5_000_000_000,
        },
        move || stop.is_stopped().then(stop::stopped),
    )
}

/// Loads `script` as a module (expecting it to return a table with a single
/// `run(parameters)` function — the entire contract between the Rust host
/// and a Lua scraper script, same as `demo-rust-fyde`'s `main.rs`) and calls
/// it with `parameters`.
fn evaluate_and_run(lua: &Lua, name: &str, script: &str, parameters: Value) -> Result<()> {
    let chunk = crate::tools::sandbox::load_source(lua, script).set_name(name);
    let scraper: Table = chunk.eval().context("evaluating Lua scraper script")?;

    let run: Function = scraper
        .get("run")
        .context("Lua script must return a table with a `run(parameters)` function")?;
    let parameters_value = lua
        .to_value(&parameters)
        .context("converting parameters to a Lua value")?;

    run.call::<()>(parameters_value)
        .context("running the scraper's `run` function")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mockall::predicate::eq;
    use serde_json::json;

    use super::super::ProgressStep;
    use super::super::cookies::{FakeCookie, MockService as MockCookiesService};
    use super::super::session::MockService as MockSessionService;
    use super::*;
    use crate::domains::documents::{MockAttributeModel, MockService as MockDocumentsService};
    use crate::domains::scripts::{FakeInstalledScript, FakeScript};
    use std::collections::HashMap;
    use uuid::Uuid;

    const TRIVIAL_SCRIPT: &str = r#"
        local M = {}
        function M.run(parameters)
        end
        return M
    "#;

    /// A reports service held in memory: the `reports::service` tests
    /// already cover what a report holds; these tests read runs back
    /// through `last_runs` when they care.
    fn any_reports() -> Arc<dyn ReportsService> {
        super::super::reports::in_memory()
    }

    fn client(
        cookies: MockCookiesService,
        session: MockSessionService,
        documents: MockDocumentsService,
    ) -> ScrapersClient {
        ScrapersClient::new(
            Arc::new(cookies),
            Arc::new(session),
            any_reports(),
            Arc::new(documents),
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn merge_cookies_prefers_the_browsers_copy_of_the_same_cookie() {
        let stale = FakeCookie::new()
            .with_origin("https://example.com")
            .with_set_cookie("session=old; Path=/")
            .build();
        let fresh = FakeCookie::new()
            .with_origin("https://example.com")
            .with_set_cookie("session=new; Path=/; HttpOnly")
            .build();

        let merged = merge_cookies(vec![stale], vec![fresh.clone()]);

        assert_eq!(merged, vec![fresh]);
    }

    #[test]
    fn merge_cookies_keeps_distinct_cookies_from_both_sides() {
        let from_http = FakeCookie::new()
            .with_origin("https://example.com")
            .with_set_cookie("csrf=1")
            .build();
        let other_host = FakeCookie::new()
            .with_origin("https://other.example.com")
            .with_set_cookie("session=a")
            .build();
        let from_browser = FakeCookie::new()
            .with_origin("https://example.com")
            .with_set_cookie("session=b")
            .build();

        let merged = merge_cookies(
            vec![from_http.clone(), other_host.clone()],
            vec![from_browser.clone()],
        );

        assert_eq!(merged, vec![from_http, other_host, from_browser]);
    }
    #[tokio::test]
    async fn run_loads_session_and_cookies_before_running_and_saves_them_after() {
        let loaded_cookie = FakeCookie::new().build();

        let mut cookies = MockCookiesService::new();
        let loaded_cookies = vec![loaded_cookie];
        cookies
            .expect_load()
            .with(eq("didaxis"))
            .times(1)
            .returning(move |_| Ok(loaded_cookies.clone()));
        // The trivial script never makes an HTTP call, so no origin is
        // "visited" this run — a loaded cookie is only re-exported for an
        // origin `fyde.http` actually visited (see `host::http::export_
        // cookies`), so the saved set comes back empty here, not unchanged.
        cookies
            .expect_save()
            .withf(|name, saved| name == "didaxis" && saved.is_empty())
            .times(1)
            .returning(|_, _| Ok(()));

        let mut session = MockSessionService::new();
        session
            .expect_load()
            .with(eq("didaxis"))
            .times(1)
            .returning(|_| Ok(json!({"cursor": "abc"})));
        session
            .expect_save()
            .withf(|name, data| name == "didaxis" && *data == json!({"cursor": "abc"}))
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client(cookies, session, MockDocumentsService::new());

        client
            .run(
                "didaxis",
                TRIVIAL_SCRIPT,
                json!({}),
                false,
                true,
                true,
                Vec::new(),
                false,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_passes_parameters_through_to_the_scripts_run_function() {
        let mut cookies = MockCookiesService::new();
        cookies.expect_load().returning(|_| Ok(Vec::new()));
        cookies.expect_save().returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session.expect_save().returning(|_, _| Ok(()));

        let client = client(cookies, session, MockDocumentsService::new());

        let script = r#"
            local M = {}
            function M.run(parameters)
                assert(parameters.username == "alice", "unexpected username")
            end
            return M
        "#;

        client
            .run(
                "didaxis",
                script,
                json!({"username": "alice"}),
                false,
                true,
                true,
                Vec::new(),
                false,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_installed_runs_the_script_with_its_installed_parameters_under_its_installation_id()
    {
        let script = FakeScript::new()
            .with_script(
                r#"
                local M = {}
                function M.run(parameters)
                    assert(parameters.username == "alice", "unexpected username")
                end
                return M
            "#,
            )
            .build();
        let installation_id = Uuid::now_v7();
        let name = installation_id.to_string();
        let installed = FakeInstalledScript::new()
            .with_installation_id(installation_id)
            .with_script(script)
            .with_parameters(HashMap::from([("username".to_string(), json!("alice"))]));

        let mut cookies = MockCookiesService::new();
        let loaded_name = name.clone();
        cookies
            .expect_load()
            .withf(move |requested| requested == loaded_name)
            .times(1)
            .returning(|_| Ok(Vec::new()));
        cookies.expect_save().returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session
            .expect_load()
            .withf(move |requested| requested == name)
            .times(1)
            .returning(|_| Ok(json!({})));
        session.expect_save().returning(|_, _| Ok(()));

        let client = client(cookies, session, MockDocumentsService::new());

        client.run_installed(&installed.build()).await.unwrap();
    }

    #[tokio::test]
    async fn run_installed_files_every_saved_document_within_the_installation_folder() {
        let script = FakeScript::new()
            .with_script(
                r#"
                local M = {}
                function M.run(parameters)
                    fyde.save_document("a.pdf", "first")
                    fyde.save_document("b.pdf", "second")
                end
                return M
            "#,
            )
            .build();
        let folder_id = Uuid::now_v7();
        let installed = FakeInstalledScript::new()
            .with_script(script)
            .with_folder_id(folder_id)
            .build();

        let mut cookies = MockCookiesService::new();
        cookies.expect_load().returning(|_| Ok(Vec::new()));
        cookies.expect_save().returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session.expect_save().returning(|_, _| Ok(()));
        let mut documents = MockDocumentsService::new();
        documents
            .expect_upload()
            .withf(move |request| request.within_folder_id == Some(folder_id))
            .times(2)
            .returning(|_| Ok(Uuid::now_v7()));

        let client = client(cookies, session, documents);

        client.run_installed(&installed).await.unwrap();
    }

    #[tokio::test]
    async fn run_installed_records_its_run_with_how_far_it_got_under_its_installation_id() {
        let script = FakeScript::new()
            .with_script(
                r#"
                local M = {}
                function M.run(parameters)
                    fyde.progress.step(fyde.progress.LISTING_DOCUMENTS)
                    fyde.progress.update(0, 2)
                    fyde.progress.step(fyde.progress.DOWNLOADING_DOCUMENTS)
                    fyde.save_document("a.pdf", "first")
                    fyde.progress.update(1, 2)
                    fyde.save_document("b.pdf", "already saved")
                    fyde.progress.update(2, 2)
                end
                return M
            "#,
            )
            .build();
        let installed = FakeInstalledScript::new().with_script(script).build();
        let (cookies, session) = any_state();
        let mut documents = MockDocumentsService::new();
        documents
            .expect_upload()
            .returning(|request| match &request.source {
                crate::domains::documents::UploadSource::Raw { name, .. } if name == "b.pdf" => {
                    Err(crate::ErrorKind::DuplicateDocument(Uuid::now_v7()).into())
                }
                _ => Ok(Uuid::now_v7()),
            });
        let client = client(cookies, session, documents);
        assert_eq!(client.last_runs().await.unwrap(), Vec::new());

        client.run_installed(&installed).await.unwrap();

        let runs = client.last_runs().await.unwrap();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.name, installed.installation_id().to_string());
        assert_eq!(run.outcome, super::super::ScraperRunOutcome::Succeeded);
        assert!(run.ended_at_ms.unwrap() >= run.started_at_ms);
        assert_eq!(run.step, Some(ProgressStep::DownloadingDocuments));
        assert_eq!(
            run.update,
            Some(super::super::ScraperRunUpdate {
                current: 2,
                total: 2
            })
        );
        assert_eq!(run.found, Some(2));
        assert_eq!(run.saved, 1);
    }

    #[tokio::test]
    async fn run_records_a_failed_run_with_its_error_code() {
        let (cookies, session) = any_state();
        let client = client(cookies, session, MockDocumentsService::new());
        let script = r#"
            local M = {}
            function M.run(parameters)
                fyde.progress.step(fyde.progress.LOGGING_IN)
                error("INVALID_CREDENTIALS", 0)
            end
            return M
        "#;

        let result = client
            .run(
                "didaxis",
                script,
                json!({}),
                false,
                true,
                true,
                Vec::new(),
                false,
            )
            .await;

        assert_eq!(
            result.unwrap_err().code(),
            crate::ErrorCode::ScraperCredentialsRejected
        );
        let run = client.last_runs().await.unwrap().remove(0);
        assert_eq!(run.name, "didaxis");
        assert_eq!(
            run.outcome,
            super::super::ScraperRunOutcome::Failed {
                code: crate::ErrorCode::ScraperCredentialsRejected
            }
        );
        assert_eq!(run.step, Some(ProgressStep::LoggingIn));
        assert_eq!(run.saved, 0);
    }

    #[tokio::test]
    async fn run_saves_session_but_deletes_cookies_when_the_script_fails() {
        let mut cookies = MockCookiesService::new();
        let stale = FakeCookie::new().build();
        cookies
            .expect_load()
            .returning(move |_| Ok(vec![stale.clone()]));
        cookies
            .expect_save()
            .withf(|_, saved| saved.is_empty())
            .times(1)
            .returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session
            .expect_save()
            .withf(|_, data| *data == json!({"partial": true}))
            .times(1)
            .returning(|_, _| Ok(()));

        let client = client(cookies, session, MockDocumentsService::new());

        let script = r#"
            local M = {}
            function M.run(parameters)
                fyde.session.partial = true
                error("boom")
            end
            return M
        "#;

        let result = client
            .run(
                "didaxis",
                script,
                json!({}),
                false,
                true,
                true,
                Vec::new(),
                false,
            )
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn run_invokes_on_progress_for_every_step_and_update_call() {
        let mut cookies = MockCookiesService::new();
        cookies.expect_load().returning(|_| Ok(Vec::new()));
        cookies.expect_save().returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session.expect_save().returning(|_, _| Ok(()));

        let received = Arc::new(Mutex::new(Vec::new()));
        let callback = received.clone();
        let on_progress: OnScraperProgress = Arc::new(move |name: &str, event| {
            callback.lock().unwrap().push((name.to_string(), event))
        });

        let client = ScrapersClient::new(
            Arc::new(cookies),
            Arc::new(session),
            any_reports(),
            Arc::new(MockDocumentsService::new()),
            Some(on_progress),
            None,
            None,
            None,
        );

        let script = r#"
            local M = {}
            function M.run(parameters)
                fyde.progress.step("logging_in")
                fyde.progress.update(1, 2)
            end
            return M
        "#;

        client
            .run(
                "didaxis",
                script,
                json!({}),
                false,
                true,
                true,
                Vec::new(),
                false,
            )
            .await
            .unwrap();

        assert_eq!(
            *received.lock().unwrap(),
            vec![
                (
                    "didaxis".to_string(),
                    ProgressEvent::Step {
                        step: ProgressStep::SettingUp
                    }
                ),
                (
                    "didaxis".to_string(),
                    ProgressEvent::Step {
                        step: ProgressStep::LoggingIn
                    }
                ),
                (
                    "didaxis".to_string(),
                    ProgressEvent::Update {
                        current: 1,
                        total: 2
                    }
                ),
            ]
        );
    }

    /// Cookie and session storage accepting any load and save.
    fn any_state() -> (MockCookiesService, MockSessionService) {
        let mut cookies = MockCookiesService::new();
        cookies.expect_load().returning(|_| Ok(Vec::new()));
        cookies.expect_save().returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session.expect_save().returning(|_, _| Ok(()));
        (cookies, session)
    }

    /// An attribute model loading as `load` says, whose hold sets the
    /// returned flag once released.
    fn attribute_model(
        load: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> (MockAttributeModel, Arc<std::sync::atomic::AtomicBool>) {
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut model = MockAttributeModel::new();
        let flag = released.clone();
        model.expect_hold().times(1).return_once(move || {
            ModelHold::new(move || flag.store(true, std::sync::atomic::Ordering::SeqCst))
        });
        model.expect_load().times(1).returning(load);
        (model, released)
    }

    async fn run_script_named(client: &ScrapersClient, name: &str, script: &str) -> Result<()> {
        client
            .run(
                name,
                script,
                json!({}),
                false,
                true,
                true,
                Vec::new(),
                false,
            )
            .await
    }

    #[tokio::test]
    async fn run_sets_up_first_holding_the_attribute_model_until_it_ends() {
        let (cookies, session) = any_state();
        let (model, released) = attribute_model(|| Ok(()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let held = released.clone();
        // Each event also records whether the model was still held then.
        let on_progress: OnScraperProgress = Arc::new(move |_name: &str, event| {
            let held = !held.load(std::sync::atomic::Ordering::SeqCst);
            seen.lock().unwrap().push((event, held));
        });
        let client = ScrapersClient::new(
            Arc::new(cookies),
            Arc::new(session),
            any_reports(),
            Arc::new(MockDocumentsService::new()),
            Some(on_progress),
            None,
            Some(Arc::new(model)),
            None,
        );
        let script = r#"
            return { run = function() fyde.progress.step(fyde.progress.LOGGING_IN) end }
        "#;

        run_script_named(&client, "didaxis", script).await.unwrap();

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                (
                    ProgressEvent::Step {
                        step: ProgressStep::SettingUp
                    },
                    true
                ),
                (
                    ProgressEvent::Step {
                        step: ProgressStep::LoggingIn
                    },
                    true
                ),
            ]
        );
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_goes_on_when_the_attribute_model_fails_to_load() {
        let (cookies, session) = any_state();
        let (model, released) =
            attribute_model(|| Err(crate::ErrorKind::ModelDownloadStatus(503).into()));
        let client = ScrapersClient::new(
            Arc::new(cookies),
            Arc::new(session),
            any_reports(),
            Arc::new(MockDocumentsService::new()),
            None,
            None,
            Some(Arc::new(model)),
            None,
        );

        run_script_named(&client, "didaxis", TRIVIAL_SCRIPT)
            .await
            .unwrap();

        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// An attribute model whose download never ends.
    struct HangingModel {
        loading: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl AttributeModel for HangingModel {
        async fn load(&self) -> Result<()> {
            self.loading.notify_one();
            std::future::pending().await
        }

        fn hold(&self) -> ModelHold {
            ModelHold::new(|| {})
        }

        async fn spans(
            &self,
            _text: String,
            _labels: Vec<String>,
            _threshold: f32,
            _max_words: usize,
        ) -> Result<Vec<crate::domains::documents::Span>> {
            unreachable!("a run never finds spans itself")
        }
    }

    #[tokio::test]
    async fn stop_ends_a_run_still_setting_up_before_it_loads_anything() {
        let loading = Arc::new(tokio::sync::Notify::new());
        // No cookie, session nor report expectation: none is touched.
        let client = Arc::new(ScrapersClient::new(
            Arc::new(MockCookiesService::new()),
            Arc::new(MockSessionService::new()),
            any_reports(),
            Arc::new(MockDocumentsService::new()),
            None,
            None,
            Some(Arc::new(HangingModel {
                loading: loading.clone(),
            })),
            None,
        ));

        let run = tokio::spawn({
            let client = client.clone();
            async move { run_script_named(&client, "didaxis", TRIVIAL_SCRIPT).await }
        });
        loading.notified().await;
        assert!(client.stop("didaxis"));

        assert_stopped(run.await.unwrap());
    }

    /// Script whose `run` asks one question, so a test's `on_question`
    /// callback runs inside the run, on its blocking thread.
    const ASKING_SCRIPT: &str = r#"
        local M = {}
        function M.run(parameters)
            fyde.session.answer = fyde.input.ask("code?")
        end
        return M
    "#;

    /// A client whose session/cookie storage accepts any load or save, with
    /// `on_question` as its question handler.
    fn asking_client(on_question: OnScraperQuestion) -> Arc<ScrapersClient> {
        let mut cookies = MockCookiesService::new();
        cookies.expect_load().returning(|_| Ok(Vec::new()));
        cookies.expect_save().returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session.expect_save().returning(|_, _| Ok(()));
        Arc::new(ScrapersClient::new(
            Arc::new(cookies),
            Arc::new(session),
            any_reports(),
            Arc::new(MockDocumentsService::new()),
            None,
            Some(on_question),
            None,
            None,
        ))
    }

    async fn run_asking(client: Arc<ScrapersClient>, name: &'static str) -> Result<()> {
        client
            .run(
                name,
                ASKING_SCRIPT,
                json!({}),
                false,
                true,
                true,
                Vec::new(),
                false,
            )
            .await
    }

    #[tokio::test]
    async fn run_runs_scrapers_with_different_names_in_parallel() {
        // Both questions only get answered once both runs are asking at
        // the same time: run one after the other, they'd time out.
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let for_callback = asked.clone();
        let client = asking_client(Arc::new(move |name: &str, _question| {
            for_callback.lock().unwrap().push(name.to_string());
            barrier.wait();
            format!("answer for {name}")
        }));

        let both = async {
            tokio::try_join!(
                run_asking(client.clone(), "didaxis"),
                run_asking(client.clone(), "impots"),
            )
        };
        tokio::time::timeout(Duration::from_secs(10), both)
            .await
            .expect("the two runs should not wait on each other")
            .unwrap();

        let mut asked = asked.lock().unwrap().clone();
        asked.sort();
        assert_eq!(asked, vec!["didaxis", "impots"]);
    }

    #[tokio::test]
    async fn run_runs_at_most_max_concurrent_runs_at_once() {
        let active = Arc::new(Mutex::new((0, 0)));
        let for_callback = active.clone();
        let client = asking_client(Arc::new(move |_name: &str, _question| {
            {
                let mut active = for_callback.lock().unwrap();
                active.0 += 1;
                active.1 = active.1.max(active.0);
            }
            std::thread::sleep(Duration::from_millis(100));
            for_callback.lock().unwrap().0 -= 1;
            "ok".to_string()
        }));

        let names = ["a", "b", "c", "d", "e"];
        assert!(names.len() > MAX_CONCURRENT_RUNS);
        futures::future::try_join_all(names.map(|name| run_asking(client.clone(), name)))
            .await
            .unwrap();

        assert_eq!(active.lock().unwrap().1, MAX_CONCURRENT_RUNS);
        assert_eq!(
            client.slots.available_permits(),
            MAX_CONCURRENT_RUNS,
            "every slot should be given back"
        );
    }

    #[tokio::test]
    async fn run_serializes_two_runs_of_the_same_scraper() {
        let active = Arc::new(Mutex::new((0, 0)));
        let for_callback = active.clone();
        let client = asking_client(Arc::new(move |_name: &str, _question| {
            {
                let mut active = for_callback.lock().unwrap();
                active.0 += 1;
                active.1 = active.1.max(active.0);
            }
            std::thread::sleep(Duration::from_millis(100));
            for_callback.lock().unwrap().0 -= 1;
            "ok".to_string()
        }));

        tokio::try_join!(
            run_asking(client.clone(), "didaxis"),
            run_asking(client.clone(), "didaxis"),
        )
        .unwrap();

        assert_eq!(active.lock().unwrap().1, 1, "runs overlapped");
        assert!(
            client.running.lock().unwrap().is_empty(),
            "the name should be forgotten once no run holds it"
        );
    }

    #[tokio::test]
    async fn run_fails_when_the_script_has_no_run_function() {
        let mut cookies = MockCookiesService::new();
        cookies.expect_load().returning(|_| Ok(Vec::new()));
        cookies.expect_save().returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session.expect_save().returning(|_, _| Ok(()));

        let client = client(cookies, session, MockDocumentsService::new());

        let result = client
            .run(
                "didaxis",
                "return {}",
                json!({}),
                false,
                true,
                true,
                Vec::new(),
                false,
            )
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn run_keeps_the_name_until_a_cancelled_runs_script_has_stopped() {
        let active = Arc::new(Mutex::new((0, 0)));
        let for_callback = active.clone();
        let (asking_tx, asking_rx) = tokio::sync::oneshot::channel::<()>();
        let asking_tx = Mutex::new(Some(asking_tx));
        let client = asking_client(Arc::new(move |_name: &str, _question| {
            {
                let mut active = for_callback.lock().unwrap();
                active.0 += 1;
                active.1 = active.1.max(active.0);
            }
            if let Some(tx) = asking_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            std::thread::sleep(Duration::from_millis(200));
            for_callback.lock().unwrap().0 -= 1;
            "ok".to_string()
        }));

        // Cancel the first run while its script is still going.
        let first = tokio::spawn(run_asking(client.clone(), "didaxis"));
        asking_rx.await.unwrap();
        first.abort();

        run_asking(client.clone(), "didaxis").await.unwrap();

        assert_eq!(active.lock().unwrap().1, 1, "runs overlapped");
    }

    /// An `on_question` handler that waits for each answer on the returned
    /// sender, and tells the returned receiver each time it's asked.
    fn held_question() -> (
        OnScraperQuestion,
        std::sync::mpsc::Sender<String>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
    ) {
        let (answer_tx, answer_rx) = std::sync::mpsc::channel::<String>();
        let answer_rx = Mutex::new(answer_rx);
        let (asked_tx, asked_rx) = tokio::sync::mpsc::unbounded_channel();
        let on_question: OnScraperQuestion = Arc::new(move |_name: &str, _question| {
            let _ = asked_tx.send(());
            answer_rx.lock().unwrap().recv().unwrap_or_default()
        });
        (on_question, answer_tx, asked_rx)
    }

    fn assert_stopped(result: Result<()>) {
        assert_eq!(
            result.unwrap_err().code(),
            crate::ErrorCode::ScraperRunStopped
        );
    }

    #[tokio::test]
    async fn stop_returns_false_when_no_run_goes_on_under_the_name() {
        let client = ScrapersClient::new(
            Arc::new(MockCookiesService::new()),
            Arc::new(MockSessionService::new()),
            any_reports(),
            Arc::new(MockDocumentsService::new()),
            None,
            None,
            None,
            None,
        );

        assert!(!client.stop("didaxis"));
    }

    #[tokio::test]
    async fn stop_interrupts_a_script_running_lua_and_keeps_its_session_and_cookies() {
        let mut cookies = MockCookiesService::new();
        cookies.expect_load().returning(|_| Ok(Vec::new()));
        // Unlike a failed run's, a stopped run's cookies are kept.
        cookies
            .expect_save()
            .withf(|_, saved| saved.len() == 1 && saved[0].set_cookie.starts_with("sid=1"))
            .times(1)
            .returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session
            .expect_save()
            .withf(|_, data| *data == json!({"reached": true}))
            .times(1)
            .returning(|_, _| Ok(()));

        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let on_progress: OnScraperProgress = Arc::new(move |_name: &str, _event| {
            let _ = started_tx.send(());
        });
        let client = Arc::new(ScrapersClient::new(
            Arc::new(cookies),
            Arc::new(session),
            any_reports(),
            Arc::new(MockDocumentsService::new()),
            Some(on_progress),
            None,
            None,
            None,
        ));

        let script = r#"
            local M = {}
            function M.run(parameters)
                fyde.http.set_cookie("https://example.com/", "sid=1; Path=/")
                fyde.session.reached = true
                fyde.progress.step("logging_in")
                while true do end
            end
            return M
        "#;
        let running = client.clone();
        let run = tokio::spawn(async move {
            running
                .run(
                    "didaxis",
                    script,
                    json!({}),
                    false,
                    true,
                    true,
                    vec!["example.com".to_string()],
                    false,
                )
                .await
        });
        started_rx.recv().await.unwrap();

        assert!(client.stop("didaxis"));

        let result = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("the stopped script should end")
            .unwrap();
        assert_stopped(result);
        assert!(client.stops.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_ends_a_run_waiting_for_an_answer_and_the_run_queued_behind_it() {
        let (on_question, answers, mut asked) = held_question();
        let client = asking_client(on_question);

        let first = tokio::spawn(run_asking(client.clone(), "didaxis"));
        asked.recv().await.unwrap();
        let queued = tokio::spawn(run_asking(client.clone(), "didaxis"));
        // Lets the queued run register and start waiting for its turn.
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(client.stop("didaxis"));

        let both = async { (first.await.unwrap(), queued.await.unwrap()) };
        let (first, queued) = tokio::time::timeout(Duration::from_secs(10), both)
            .await
            .expect("a stop shouldn't wait for the question's answer");
        assert_stopped(first);
        assert_stopped(queued);

        // A run started after the stop isn't affected by it. The first
        // run's abandoned handler takes the first answer.
        let later = tokio::spawn(run_asking(client.clone(), "didaxis"));
        asked.recv().await.unwrap();
        answers.send("late".to_string()).unwrap();
        answers.send("ok".to_string()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), later)
            .await
            .expect("the later run should finish")
            .unwrap()
            .unwrap();

        assert!(!client.stop("didaxis"));
        assert!(client.stops.lock().unwrap().is_empty());
    }

    #[test]
    fn sandboxed_lua_has_no_filesystem_process_or_module_loading_access() {
        let lua = sandboxed_lua(StopSignal::new()).unwrap();

        for global in [
            "os", "io", "require", "dofile", "loadfile", "load", "package", "debug",
        ] {
            assert!(
                matches!(
                    lua.globals().get::<mlua::Value>(global).unwrap(),
                    mlua::Value::Nil
                ),
                "expected global {global:?} to be unavailable in the sandboxed scraper lua vm"
            );
        }
    }

    #[test]
    fn sandboxed_lua_can_still_run_safe_lua() {
        let lua = sandboxed_lua(StopSignal::new()).unwrap();

        let sum: i64 = lua.load("return 1 + 41").eval().unwrap();
        assert_eq!(sum, 42);

        let upper: String = lua.load(r#"return string.upper("ok")"#).eval().unwrap();
        assert_eq!(upper, "OK");

        let len: i64 = lua.load(r#"return utf8.len("héllo")"#).eval().unwrap();
        assert_eq!(len, 5);
    }

    #[tokio::test]
    async fn run_rejects_a_script_that_tries_to_reach_the_os_or_filesystem() {
        let mut cookies = MockCookiesService::new();
        cookies.expect_load().returning(|_| Ok(Vec::new()));
        cookies.expect_save().returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session.expect_save().returning(|_, _| Ok(()));

        let client = client(cookies, session, MockDocumentsService::new());

        let script = r#"
            local M = {}
            function M.run(parameters)
                os.execute("echo should not run")
            end
            return M
        "#;

        let result = client
            .run(
                "didaxis",
                script,
                json!({}),
                false,
                true,
                true,
                Vec::new(),
                false,
            )
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn run_blocks_an_http_call_to_a_domain_outside_allowed_domains() {
        let mut cookies = MockCookiesService::new();
        cookies.expect_load().returning(|_| Ok(Vec::new()));
        cookies.expect_save().returning(|_, _| Ok(()));
        let mut session = MockSessionService::new();
        session.expect_load().returning(|_| Ok(json!({})));
        session.expect_save().returning(|_, _| Ok(()));

        let client = client(cookies, session, MockDocumentsService::new());

        let script = r#"
            local M = {}
            function M.run(parameters)
                fyde.http.get("https://evil.example.com/steal")
            end
            return M
        "#;

        let result = client
            .run(
                "didaxis",
                script,
                json!({}),
                false,
                true,
                true,
                vec!["allowed.example.com".to_string()],
                false,
            )
            .await;

        let err = result.unwrap_err().to_string();
        assert!(err.contains("evil.example.com"), "unexpected error: {err}");
    }
}
