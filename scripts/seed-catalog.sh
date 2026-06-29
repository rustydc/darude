# Single source of truth for the seeded app catalog.
#
# platformd hardcodes NO default catalog: maybe_seed_defaults installs
# exactly the app dirs named in DARUDE_SEED_APPS (colon-separated,
# relative to DARUDE_WORKSPACE) and nothing when it is unset. The full
# production catalog lives here, in one place — sourced by the boot paths
# that want it whole: scripts/dev-setup.sh and the deploy container's CMD.
# (The e2e scripts instead seed a minimal per-scenario set via lib-e2e.sh's
# seed_apps, so a test boots only the grains it launches.)
#
# darude_prod_catalog echoes the production apps as a colon-separated
# list. The hidden TEST fixtures (llm-fake, cap-echo, subagent-ctl) are
# NOT here. Entries whose manifest is absent on a given host (a bridged
# app whose fetch.sh hasn't run) are skipped by the seeder, so this list
# is safe everywhere.
darude_prod_catalog() {
  local A=platformd-rs/crates/apps
  local apps=(
    # Agent + building blocks (the agent package bundles these as
    # sub-grains; installing them standalone too lets advanced users
    # powerbox them into other grains).
    "$A/llm-openai-provider"
    "$A/llm-anthropic-provider"
    "$A/llm-router"
    "$A/llm-enforcer"
    "$A/basic-chat"
    "$A/web-fetch"
    "$A/web-search"
    "$A/code-exec"
    "$A/workspace-monitor"
    "$A/agent"
    # Bridged third-party grains (each apps/<x>/fetch.sh|build.sh stages
    # its upstream on the host before launch).
    apps/wave
    apps/rustpad
    apps/hedgedoc
    apps/photoprism
    apps/memos
    apps/grist
    apps/miniflux
    apps/mealie
    apps/nodered
    apps/forgejo
    apps/workspace
  )
  local IFS=:
  echo "${apps[*]}"
}

# The first-party subset of the catalog — our own grains, fully trusted.
# Suitable for DARUDE_SEED_PRIVILEGED_APPS (the host-kernel / crun tier):
# these are cooperative first-party code, not the third-party bridges,
# which stay on the gVisor default. Echoes a colon-separated list.
darude_firstparty_catalog() {
  local A=platformd-rs/crates/apps
  local apps=(
    "$A/llm-openai-provider"
    "$A/llm-anthropic-provider"
    "$A/llm-router"
    "$A/llm-enforcer"
    "$A/basic-chat"
    "$A/web-fetch"
    "$A/web-search"
    "$A/code-exec"
    "$A/workspace-monitor"
    "$A/agent"
  )
  local IFS=:
  echo "${apps[*]}"
}
