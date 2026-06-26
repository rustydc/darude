import { Hook, PluginManager } from "@server/utils/PluginManager";
import config from "../plugin.json";
import router from "./auth/proxy";

// Gated on PROXY_AUTH_ENABLED so a plain `yarn dev` outside the grain is
// unaffected; start.sh sets it. When enabled this is the ONLY auth provider
// registered (no SSO env is set), so Outline's login surface offers exactly one
// option that completes from the trusted headers with no external round-trip.
const enabled = process.env.PROXY_AUTH_ENABLED === "true";

if (enabled) {
  PluginManager.add({
    ...config,
    type: Hook.AuthProvider,
    value: { router, id: config.id },
  });
}
