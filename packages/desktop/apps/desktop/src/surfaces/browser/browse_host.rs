//! Desktop host adapter implementing [`BrowseHost`] and [`Feature<App>`] for the native `browse`
//! relay integration (silent install, `/in-app` WS bridge, remote `client-mcp` bridge, and
//! pairing banner).

use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

use opencode_kernel::{Feature, KernelBuilder};
use opencode_kit::client::Server;
use opencode_kit::servers::ServerKey;
use rune::{Tracked, Tx};
use rustc_hash::FxHasher;

use crate::panels::tabs::{close_session_tab, session_tab_pane};
use crate::panels::{NewTabEntry, SIDE, SessionPane, SessionSideState, panel_key};
use crate::{App, Route, Source};

use super::PLUGIN;
use super::browse::{BROWSE_BRIDGE, BrowseFolder, BrowseHost, BrowseWindowState};
use super::host::AgentTabTarget;

pub struct BrowseBridgeFeature;

impl Feature<App> for BrowseBridgeFeature {
    fn id(&self) -> &'static str {
        "browse-bridge"
    }

    fn register(&self, builder: &mut KernelBuilder<App>) {
        super::diag_log::configure(crate::dirs::logs);
        builder.register_slot(&BROWSE_BRIDGE);
        builder.add_setup("browse_bridge.waker", |s, w| {
            super::browse::setup(s, w);
        });
        builder
            .schedule(crate::tick::stage::REACT_PANELS, "browse_bridge.poll", |s, _, tx| {
                super::browse::poll(s, tx)
            })
            .after("browser.poll");
    }
}

fn env_active(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        let Some(text) = value.to_str() else { return true };
        let trimmed = text.trim();
        !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
    })
}

fn process_allows_browse() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    *ALLOWED.get_or_init(|| {
        if crate::headless()
            || crate::launch::drive::requested()
            || crate::demo::requested()
            || crate::arg("--fixture").is_some()
            || crate::dirs::rooted()
        {
            return false;
        }
        if std::env::args_os()
            .nth(1)
            .is_some_and(|arg| arg == "--stage-warm" || arg == "--warm-gpu")
        {
            return false;
        }
        !["CI", "RUNE_HEADLESS", "RUNE_VERIFY", "RUNE_STAGE_WARM", "OPENCODE_STAGE_WARM"]
            .into_iter()
            .any(env_active)
    })
}

impl BrowseHost for App {
    fn browse_untracked(&self) -> &BrowseWindowState {
        self.kernel.slots.untracked(&BROWSE_BRIDGE)
    }

    fn browse_mut(&mut self) -> &mut BrowseWindowState {
        self.kernel.slots.get_mut(&BROWSE_BRIDGE)
    }

    fn browse_enabled(&self) -> bool {
        process_allows_browse()
            && self.fixture_run.stage.is_none()
            && self.live()
            && !self.browser_unsupported()
    }

    fn build_channel(&self) -> &'static str {
        crate::updater::build_channel()
    }

    fn find_session_owner(&self, sid: &str) -> Option<(ServerKey, String, String)> {
        let active = crate::servers::runtime::active(self);
        let on_active = matches!(
            Tracked::untracked(&self.route),
            Route::Session { server, id } if server == active && id == sid
        ) || Tracked::untracked(&self.tabs)
            .iter()
            .any(|t| !t.is_draft() && t.server == *active && t.id == sid)
            || self.session_untracked(sid).is_some();

        let key = if on_active {
            active.clone()
        } else if let Some(k) = crate::servers::runtime::session_server_key(self, sid) {
            k
        } else if let Some(k) = Tracked::untracked(&self.tabs)
            .iter()
            .find(|t| !t.is_draft() && t.id == sid)
            .map(|t| t.server.clone())
        {
            k
        } else {
            return None;
        };

        let root = if key == *active {
            App::panel_root(self, sid).to_owned()
        } else {
            crate::session_state::tab_root_of(self, &key, sid).into_owned()
        };
        let dir = self.browser_session_directory_for(Some(&key), sid, None);
        Some((key, root, dir))
    }

    fn active_session_target(&self) -> Option<(ServerKey, String, String, String)> {
        let (key, sid) = match Tracked::untracked(&self.route) {
            Route::Session { server, id } => (server.clone(), id.clone()),
            _ => return None,
        };
        let active = crate::servers::runtime::active(self);
        let root = if key == *active {
            App::panel_root(self, &sid).to_owned()
        } else {
            crate::session_state::tab_root_of(self, &key, &sid).into_owned()
        };
        let dir = self.browser_session_directory_for(Some(&key), &sid, None);
        Some((key, sid, root, dir))
    }

    fn browse_folders_stamp(&self) -> u64 {
        let mut h = FxHasher::default();
        (Tracked::id(&self.source), Tracked::version(&self.source)).hash(&mut h);
        (Tracked::id(&self.route), Tracked::version(&self.route)).hash(&mut h);
        (Tracked::id(&self.tabs), Tracked::version(&self.tabs)).hash(&mut h);
        (Tracked::id(&self.running), Tracked::version(&self.running)).hash(&mut h);
        (Tracked::id(&self.inboxes), Tracked::version(&self.inboxes)).hash(&mut h);
        (Tracked::id(&self.pending), Tracked::version(&self.pending)).hash(&mut h);
        (Tracked::id(&self.launch), Tracked::version(&self.launch)).hash(&mut h);
        self.checkout.parked_browser_rpc_stamp().hash(&mut h);
        h.finish()
    }

    fn open_folders_snapshot(&self) -> Vec<BrowseFolder> {
        if crate::launch::waiting(self) {
            return Vec::new();
        }
        let mut out = Vec::new();
        let active = crate::servers::runtime::active(self);
        let active_live = match Tracked::untracked(&self.source) {
            Source::Live { server, allow_send, .. } if *allow_send => Some(server.clone()),
            _ => None,
        };

        let mut push_folder = |key: &ServerKey, dir: &str| {
            if dir.is_empty() {
                return;
            }
            let srv = if key == active {
                active_live.clone()
            } else {
                crate::servers::runtime::live_server_for_key(self, key)
            };
            let Some(server) = srv else { return };
            let is_local = key.is_sidecar() && server.is_local();
            out.push(BrowseFolder {
                server,
                directory: dir.to_owned(),
                is_local,
            });
        };

        // 1. Active routed session or draft directory (matching `rune_mcp`).
        match Tracked::untracked(&self.route) {
            Route::Session { server, id } => {
                let dir = self.browser_session_directory_for(Some(server), id, None);
                push_folder(server, &dir);
            }
            Route::Draft(_) => {
                let dir = App::draft_dir(self);
                push_folder(active, dir);
            }
            Route::Home | Route::Automations => {}
        }

        // 2. Actively busy open tabs across active and parked servers (matching `rune_mcp`).
        let tabs = Tracked::untracked(&self.tabs);
        if !tabs.is_empty() {
            let busy_roots = self.busy_roots_untracked();
            for t in tabs {
                if t.is_draft() || t.directory.is_empty() {
                    continue;
                }
                let busy = if t.server == *active {
                    busy_roots.contains(t.id.as_str())
                } else {
                    self.checkout.snap_busy(&t.server, &t.id)
                };
                if busy {
                    push_folder(&t.server, &t.directory);
                }
            }
        }
        out
    }

    fn live_server_for_key(&self, key: &ServerKey) -> Option<Server> {
        crate::servers::runtime::live_server_for_key(self, key)
    }

    fn ensure_remote_tunnel(&mut self, server_key: &ServerKey) {
        super::tunnel::ensure_remote_tunnel(self, server_key);
    }

    fn grant_remote_navigation(&self, server_key: &ServerKey, sid: Option<&str>, url: &str) {
        super::tunnel::grant_remote_navigation_for(self, Some(server_key), sid, url);
    }

    fn open_browse_tab(
        &mut self,
        server: &ServerKey,
        sid: &str,
        target: AgentTabTarget,
        focus: bool,
    ) -> Option<u64> {
        open_agent_tab(self, server, sid, target, focus, !focus, true)
    }

    fn close_browse_tab(&mut self, server: &ServerKey, sid: &str, tab_id: u64, tx: &mut Tx) {
        close_silent_strip_tab(self, server, sid, tab_id, Some(tx));
    }
}

struct StripClose<'a> {
    shared: bool,
    active_panel: Option<&'a str>,
    key: &'a str,
}

fn remove_tab_from_strip(
    strip_sid: &str,
    st: &mut SessionSideState,
    adding: &[NewTabEntry],
    shared_open: &mut Option<bool>,
    ctx: &StripClose<'_>,
) -> bool {
    if !st.tab_state.tabs.all.iter().any(|k| k == ctx.key) {
        return false;
    }
    let was_pane = session_tab_pane(&st.tab_state.tabs, ctx.key);
    st.tab_state = close_session_tab(&st.tab_state, ctx.key);
    if was_pane == SessionPane::Bottom
        && st
            .tab_state
            .tabs
            .all
            .iter()
            .all(|k| session_tab_pane(&st.tab_state.tabs, k) != SessionPane::Bottom)
    {
        st.bottom_open = false;
    }
    if st.tab_state.tabs.all.is_empty() {
        let side_new =
            adding.iter().any(|n| n.session_id == strip_sid && n.pane != SessionPane::Bottom);
        if !side_new {
            if ctx.shared && ctx.active_panel == Some(strip_sid) {
                *shared_open = Some(false);
            } else {
                st.visibility.step(false);
            }
        }
    }
    true
}

/// Opens an agent web or preview tab; when `background` is true, preserves the session strip's
/// open state, active tab, and focused page.
fn open_agent_tab(
    app: &mut App,
    server: &ServerKey,
    sid: &str,
    target: AgentTabTarget,
    focus: bool,
    background: bool,
    keep_keyboard: bool,
) -> Option<u64> {
    let open = move |app: &mut App| match target {
        AgentTabTarget::Web(url) => {
            app.open_new_agent_browser_tab_for_owner(server, Some(sid), &url, None, focus)
        }
        AgentTabTarget::Preview { display_url, spec } => app.open_resolved_preview_tab_for(
            Some(server),
            Some(sid),
            &display_url,
            spec,
            None,
            focus,
            Some(browser_pane::TabDriver::Agent),
        ),
    };
    if !background {
        return Some(open(app));
    }
    let (focused, on_active) = (
        app.workspace_panes.browser.host.focused_tab_id(),
        *server == *crate::servers::runtime::active(app),
    );
    let strip = if on_active {
        App::panel_root(app, sid).to_owned()
    } else {
        crate::session_state::tab_root_of(app, server, sid).into_owned()
    };
    let (before, shared_open, pane_focus) = {
        let side = app.kernel.slots.get(&SIDE);
        (side.sessions.get(&strip).cloned(), side.shared_open, side.active_pane_focus)
    };
    let id = if keep_keyboard { app.keeping_keyboard(open) } else { open(app) };
    if on_active
        && App::active_session_id(app)
            .is_some_and(|active| App::panel_root(app, active) == strip)
        && !Tracked::untracked(&app.plugins)
            .running()
            .any(|(_, p)| p.manifest.id == PLUGIN)
    {
        app.later(Box::new(|app: &mut App, _: &mut Tx| {
            let _ = crate::plugin_host::ensure_plugin_running(app, PLUGIN);
        }));
    }
    let key = panel_key(PLUGIN, &id.to_string());
    let side = app.kernel.slots.get_mut(&SIDE);
    side.shared_open = shared_open;
    side.active_pane_focus = pane_focus;
    let mut kept = before.unwrap_or_default();
    if !kept.tab_state.tabs.all.contains(&key) {
        kept.tab_state.tabs.all.push(key);
    }
    side.sessions.insert(strip, kept);
    if let Some(prev) = focused.filter(|prev| *prev != id) {
        app.workspace_panes.browser.host.focus_tab(prev);
    }
    App::mark_browser_tab_unseen(app, id);
    Some(id)
}

/// Closes `tab_id` from its strip and browser host without recording a Recently Closed (`⇧⌘T`)
/// entry and without moving keyboard focus.
fn close_silent_strip_tab(
    app: &mut App,
    server: &ServerKey,
    sid: &str,
    tab_id: u64,
    tx: Option<&mut Tx>,
) {
    let composer_focused = app.composer.focused;
    let (side_focus, active_pane_focus) = {
        let side = app.kernel.slots.untracked(&SIDE);
        (side.focus.mode(), side.active_pane_focus)
    };
    let shared = app.settings.shared_side_panel;
    let on_active = *server == *crate::servers::runtime::active(app);
    let active_panel =
        on_active.then(|| App::panel_session_id(app).map(str::to_owned)).flatten();
    let root = if on_active {
        App::panel_root(app, sid).to_owned()
    } else {
        crate::session_state::tab_root_of(app, server, sid).into_owned()
    };
    let key = panel_key(PLUGIN, &tab_id.to_string());
    let ctx = StripClose { shared, active_panel: active_panel.as_deref(), key: &key };

    let mut cleared_strips = Vec::new();
    let has_key = |st: &SessionSideState| st.tab_state.tabs.all.iter().any(|k| k == ctx.key);
    if app.kernel.slots.try_untracked(&SIDE).is_some_and(|side| {
        side.sessions.get(&root).is_some_and(has_key) || side.sessions.values().any(has_key)
    }) {
        let side = app.kernel.slots.get_mut(&SIDE);
        let mut pruned = false;
        if let Some(st) = side.sessions.get_mut(&root)
            && remove_tab_from_strip(&root, st, &side.adding, &mut side.shared_open, &ctx)
        {
            cleared_strips.push(root.clone());
            pruned = true;
        }
        if !pruned {
            for (strip_sid, st) in &mut side.sessions {
                if remove_tab_from_strip(strip_sid, st, &side.adding, &mut side.shared_open, &ctx)
                {
                    cleared_strips.push(strip_sid.clone());
                }
            }
        }
    }
    for strip in &cleared_strips {
        crate::panels::width::clear_panel_compact(app, strip, &key);
    }

    app.forget_browser_tab(tab_id);

    app.composer.focused = composer_focused;
    let panels_closed = !app.side_open() && !app.bottom_open();
    if panels_closed && side_focus.is_focused() {
        if app.kernel.slots.try_untracked(&SIDE).is_some_and(|side| side.focus.is_focused()) {
            app.kernel.slots.get_mut(&SIDE).focus.blur();
        }
    } else if app.kernel.slots.try_untracked(&SIDE).is_some_and(|side| {
        side.focus.mode() != side_focus || side.active_pane_focus != active_pane_focus
    }) {
        let side = app.kernel.slots.get_mut(&SIDE);
        side.focus.restore(side_focus);
        side.active_pane_focus = active_pane_focus;
    }

    if App::browser_panel_shows(app, server, sid) {
        app.sync_visible_browser_tabs();
        if let Some(tx) = tx {
            tx.request_cold_trim();
        }
    }
}
