import Router from "koa-router";
import { Client, UserRole } from "@shared/types";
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
const H_PERMISSIONS = "x-darude-permissions";

// Grant rights (X-Darude-Permissions) -> Outline role. owner->Admin,
// edit/write->Member, view/read->Viewer.
function roleFromPermissions(header: string): UserRole | undefined {
  const perms = header
    .toLowerCase()
    .split(",")
    .map((s) => s.trim());
  const has = (p: string) => perms.includes(p);
  if (has("owner")) {
    return UserRole.Admin;
  }
  if (has("edit") || has("write")) {
    return UserRole.Member;
  }
  if (has("view") || has("read")) {
    return UserRole.Viewer;
  }
  return undefined;
}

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

  // Reconcile the Outline role from the grant rights on every login. The User
  // model self-guards the last admin (BeforeUpdate checkRoleChange throws if a
  // demotion would orphan the team), so a role change that would leave no admin
  // is rejected there and we simply swallow it. An absent/empty permissions
  // header leaves the provisioned role (first user Admin, rest Member) untouched.
  const desiredRole = roleFromPermissions(ctx.get(H_PERMISSIONS));
  if (desiredRole && result.user.role !== desiredRole) {
    try {
      await result.user.update({ role: desiredRole });
    } catch (err) {
      Logger.info("authentication", "proxy auth role reconcile skipped", {
        email,
        desiredRole,
        reason: (err as Error).message,
      });
    }
  }

  Logger.info("authentication", "proxy auth signed in user", {
    email,
    role: result.user.role,
    isNewUser: result.isNewUser,
    isNewTeam: result.isNewTeam,
  });

  // signIn writes the per-user session cookie (User.jwtSecret-signed) and
  // redirects into the team.
  await signIn(ctx, "proxy", {
    user: result.user,
    team: result.team,
    isNewTeam: result.isNewTeam,
    client: Client.Web,
  });
});

export default router;
