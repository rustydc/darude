# Single source of truth for the seeded app catalog.
#
# platformd hardcodes NO default catalog: maybe_seed_defaults installs
# exactly the app dirs named in DARUDE_SEED_APPS (colon-separated,
# relative to DARUDE_WORKSPACE) and nothing when it is unset. Every boot
# path builds that list from here — scripts/dev-setup.sh, the e2e scripts
# (via lib-e2e.sh's seed_test_fixtures), and the deploy container's CMD —
# so the production catalog lives in exactly one place.
#
# darude_prod_catalog echoes the production apps as a colon-separated
# list. The hidden TEST fixtures (llm-fake, cap-echo, subagent-ctl) are
# NOT here — callers that need them append explicitly. Entries whose
# manifest is absent on a given host (a bridged app whose fetch.sh hasn't
# run) are skipped by the seeder, so this list is safe everywhere.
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
