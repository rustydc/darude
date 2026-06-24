import Router from "koa-router";
import { Client } from "@shared/types";
import accountProvisioner from "@server/commands/accountProvisioner";
import { createContext } from "@server/context";
import env from "@server/env";
import Logger from "@server/logging/Logger";
import type { APIContext } from "@server/types";
import { signIn } from "@server/utils/authentication";

const router = new Router();

// Identity headers injected — and scrubbed from clients — by platformd's reverse
// proxy. X-Darude-Username is the stable per-grain handle. There is no email
// header on the darude side, and Outline keys users by email, so we synthesize a
// stable address from the handle. Trusting these headers is sound precisely
// because the proxy strips any client-supplied copy before forwarding.
const H_USERNAME = "x-darude-username";
const H_USER_ID = "x-darude-user-id";
const H_DISPLAY = "x-darude-display-name";

const EMAIL_DOMAIN = process.env.PROXY_AUTH_EMAIL_DOMAIN || "grain.darude.local";
const TEAM_SUBDOMAIN = process.env.PROXY_AUTH_TEAM_SUBDOMAIN || "wiki";

// GET /auth/proxy — completes a login from the trusted headers. No external
// round-trip: read identity, find-or-create the user in the single team, mint
// the session cookie.
router.get("proxy", async (ctx: APIContext) => {
  const username = ctx.get(H_USERNAME);
  if (!username) {
    ctx.redirect("/?notice=auth-error&description=Missing+proxy+identity");
    return;
  }

  const externalId = ctx.get(H_USER_ID) || username;
  const name = ctx.get(H_DISPLAY) || username;
  const email = `${username}@${EMAIL_DOMAIN}`.toLowerCase();

  // accountProvisioner: on the first ever call it creates the single team (and
  // its onboarding collection); thereafter it find-or-creates the user by email
  // within that team. Multi-user falls out for free — every distinct
  // X-Darude-Username becomes its own Outline user. emailVerified must be true
  // (trusted header) or userProvisioner rejects an unverified provisioning.
  const provisionCtx = createContext({ ip: ctx.ip });
  const result = await accountProvisioner(provisionCtx, {
    team: {
      name: env.APP_NAME,
      subdomain: TEAM_SUBDOMAIN,
    },
    user: {
      name,
      email,
      emailVerified: true,
    },
    authenticationProvider: {
      name: "proxy",
      providerId: "proxy",
    },
    authentication: {
      providerId: externalId,
      scopes: [],
    },
  });

  Logger.info("authentication", "proxy auth signed in user", {
    email,
    isNewUser: result.isNewUser,
    isNewTeam: result.isNewTeam,
  });

  // signIn writes the per-user session cookie (User.jwtSecret-signed) and
  // redirects into the team. NB: role mapping from X-Darude-Permissions
  // (owner->Admin, edit->Member, view->Viewer) is a deliberate follow-up — for
  // the spike, teamProvisioner's default roles apply (first user Admin, rest
  // Member). See README.
  await signIn(ctx, "proxy", {
    user: result.user,
    team: result.team,
    isNewTeam: result.isNewTeam,
    client: Client.Web,
  });
});

export default router;
