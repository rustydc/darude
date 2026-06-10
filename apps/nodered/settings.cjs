// Node-RED settings for the darude grain.
//
// This file IS the darude integration — Node-RED needs no source patch.
// Two trust paths, both pure config:
//
//   1. The web EDITOR authenticates via a header Passport strategy
//      (adminAuth.type "strategy" + autoLogin). DarudeStrategy reads the
//      platformd-injected X-Darude-Username + X-Darude-Permissions and
//      mints a session token scoped to the accessor's grant — so the
//      editor is passwordless AND per-accessor read-only vs read/write.
//
//   2. The capnp BRIDGE's Admin API calls authenticate via header-token
//      auth (adminAuth.tokens + tokenHeader = "x-darude-username"). Those
//      calls get full runtime permission; the bridge enforces read/write
//      itself from the grant (NoderedBridge.can_write).
//
// The platformd proxy scrubs any client-supplied X-Darude-* before
// injecting the real values, so the headers are authoritative. With
// DarudeStrategy registered, no username/password is ever stored or
// prompted.

// A minimal Passport strategy. We deliberately avoid `require("passport")`
// (it isn't resolvable from the grain's settings path) — Passport only
// needs an object with a `.name` and an `.authenticate(req)` method that
// calls the success/fail/error callbacks Passport attaches per request.
function DarudeStrategy(options, verify) {
    this.name = "darude";
    this._verify = verify;
}
DarudeStrategy.prototype.authenticate = function (req) {
    var self = this;
    var username = req.headers["x-darude-username"];
    if (!username) {
        return this.fail(401);
    }
    var perms = (req.headers["x-darude-permissions"] || "").toLowerCase();
    var canWrite = perms.split(",").some(function (p) {
        p = p.trim();
        return p === "write" || p === "owner";
    });
    var profile = { username: username, permissions: canWrite ? "*" : "read" };
    this._verify(profile, function (err, user) {
        if (err) {
            return self.error(err);
        }
        if (!user) {
            return self.fail(401);
        }
        self.success(user);
    });
};

module.exports = {
    uiHost: "127.0.0.1",
    uiPort: 1880,

    // State lives in the grain (set by start.sh); evicted cleanly on
    // hibernation.
    userDir: process.env.NODERED_USER_DIR,
    flowFile: "flows.json",
    // Stable secret for encrypting stored node credentials. start.sh
    // generates + persists one so credentials survive restarts.
    credentialSecret: process.env.NODERED_CREDENTIAL_SECRET || false,

    httpAdminRoot: "/",
    httpNodeRoot: "/",

    adminAuth: {
        // --- editor (browser) ---
        type: "strategy",
        strategy: {
            name: "darude",
            label: "darude",
            // autoLogin → the editor redirects straight through the
            // strategy on load; no login button, no password.
            autoLogin: true,
            strategy: DarudeStrategy,
            options: {},
        },
        // completeVerify() hands the strategy's profile here; we pass it
        // through so the minted token is scoped to the accessor's
        // computed permissions ("*" for write/owner, "read" otherwise).
        authenticate: function (profile) {
            return Promise.resolve(profile);
        },

        // --- Admin API (the capnp bridge) ---
        // Trust the same handle header; grant full runtime perms (the
        // bridge enforces read/write from the grant's rights).
        tokenHeader: "x-darude-username",
        tokens: function (token) {
            return Promise.resolve({ username: token, permissions: "*" });
        },
        users: function (username) {
            return Promise.resolve({ username: username, permissions: "*" });
        },
    },

    // The grain is single-tenant per accessor-set; the projects feature
    // (git-backed multi-project) only muddies the grain-per-workspace
    // model, so leave it off.
    editorTheme: {
        projects: { enabled: false },
        tours: false,
        // Disable the palette manager. The grain sits in an empty netns
        // (no egress), so the editor's "check for updates" probe to the
        // flow-library catalogue / npm can never succeed — it only
        // produces the update-check prompt. editable:false turns the
        // manager off and catalogues:[] stops any catalogue fetch, so the
        // editor never reaches out. Installed nodes still work.
        palette: {
            editable: false,
            catalogues: [],
        },
    },

    // Modern Node-RED governs palette install/update via `externalModules`,
    // not `editorTheme.palette.editable` (which only hides the manager UI in
    // older versions). With egress blocked, the editor's update check just
    // fails and nags. Turn the whole thing off here so no install/update/
    // catalogue request is ever attempted.
    externalModules: {
        autoInstall: false,
        palette: {
            allowInstall: false,
            allowUpdate: false,
            allowUpload: false,
        },
        modules: {
            allowInstall: false,
        },
    },

    // Opt out of usage telemetry / the phone-home that drives the
    // update/usage prompt — the grain has no egress anyway.
    telemetryEnabled: false,

    functionGlobalContext: {},

    logging: {
        console: {
            level: process.env.NODERED_LOG_LEVEL || "info",
            metrics: false,
            audit: false,
        },
    },

    // Expose the strategy for tests (apps/nodered/test.sh exercises the
    // read/write mapping without launching Node-RED). Non-enumerable so it
    // never leaks into Node-RED's settings handling.
};
Object.defineProperty(module.exports, "__darudeStrategy", {
    value: DarudeStrategy,
    enumerable: false,
});
