#!/usr/bin/env bash
# One-shot EC2 host setup for hosted Darude (deploy/README.md, steps 3-7).
#
# Automates everything after the AWS console clicks: the btrfs data
# volume (reflink-fast grain-template clones), Docker, the repo clone,
# .env scaffolding, the compose override that makes template cloning
# copy-on-write, the optional bridged-app catalog build, and the
# compose build/launch itself.
#
# What it does NOT do (the console half): allocate the Elastic IP,
# open 80/443 in the security group, create the two Route 53 A records
# (apex + wildcard), or mint the IAM user for Caddy's DNS-01. Those
# stay yours; the script prints a checklist at the end.
#
# Usage (fresh Ubuntu 24.04 x86_64 box, as the default login user):
#
#   # minimal: no CoW volume, byte-copy clones, prints next steps
#   ./ec2-setup.sh --host darude.example.com --email you@example.com
#
#   # with a dedicated btrfs volume for reflink clones + the catalog:
#   ./ec2-setup.sh --host darude.example.com --email you@example.com \
#                  --device /dev/nvme1n1 --with-apps --up
#
# Also runnable before the repo exists (it clones the repo itself).
# Public repo:
#   curl -fsSLO https://raw.githubusercontent.com/rustydc/darude/main/deploy/ec2-setup.sh
#   bash ec2-setup.sh --host ... --email ... --device /dev/nvme1n1
#
# Private repo — bootstrap through gh (device-flow login, no PAT to
# mint or paste; `gh` is in the Ubuntu 24.04 archive):
#   sudo apt-get update && sudo apt-get install -y gh
#   gh auth login --hostname github.com --git-protocol https --web
#   gh api -H "Accept: application/vnd.github.raw" \
#       repos/rustydc/darude/contents/deploy/ec2-setup.sh > ec2-setup.sh
#   bash ec2-setup.sh --host ... --email ... --device /dev/nvme1n1
# The script reuses that gh login for the clone (it runs
# `gh auth setup-git`, installing gh as git's credential helper — which
# also covers later `git pull`s in the checkout). If the repo isn't
# anonymously readable and gh isn't logged in yet, the script starts
# the device-flow login itself (or dies with instructions under -y).
#
# Idempotent: every phase checks before it acts, so re-running after a
# partial failure (or to add --with-apps later) is safe. The only
# destructive operation — mkfs on --device — refuses to touch a disk
# that is mounted or carries an existing filesystem signature unless
# you also pass --wipe.
#
# Flags:
#   --host <fqdn>     DARUDE_SHELL_HOST for .env (e.g. darude.example.com)
#   --email <addr>    ACME_EMAIL for .env (Let's Encrypt expiry notices)
#   --device <dev>    block device to format as the btrfs data volume
#   --encrypted       require the managed LUKS2 volume (see encrypted-storage.md)
#   --wipe            allow mkfs over an existing filesystem signature
#   --mount <dir>     btrfs mountpoint / data root   (default /srv/darude)
#   --repo <url>      repo to clone (default https://github.com/rustydc/darude.git)
#   --branch <name>   branch to clone                (default main)
#   --with-apps       host toolchain + scripts/build-apps.sh (bridged
#                     catalog + sealed state templates; ~30-60 min)
#   --up              docker compose build && up -d at the end
#   -y                skip confirmation prompts
#
# AWS credentials for Caddy's Route 53 DNS-01 are deliberately not
# flags (argv leaks into `ps`/shell history): export AWS_ACCESS_KEY_ID
# and AWS_SECRET_ACCESS_KEY before running, or edit deploy/.env after.

set -euo pipefail

MOUNT=/srv/darude
REPO_URL=https://github.com/rustydc/darude.git
BRANCH=main
DEVICE="" HOST="" EMAIL=""
ENCRYPTED=0 WIPE=0 WITH_APPS=0 UP=0 ASSUME_YES=0

while [ $# -gt 0 ]; do
  case "$1" in
    --host)    HOST=$2; shift 2 ;;
    --email)   EMAIL=$2; shift 2 ;;
    --device)  DEVICE=$2; shift 2 ;;
    --encrypted) ENCRYPTED=1; shift ;;
    --wipe)    WIPE=1; shift ;;
    --mount)   MOUNT=$2; shift 2 ;;
    --repo)    REPO_URL=$2; shift 2 ;;
    --branch)  BRANCH=$2; shift 2 ;;
    --with-apps) WITH_APPS=1; shift ;;
    --up)      UP=1; shift ;;
    -y|--yes)  ASSUME_YES=1; shift ;;
    -h|--help) awk 'NR>1 { if (!/^#/) exit; sub(/^# ?/,""); print }' "$0"; exit 0 ;;
    *) echo "ec2-setup: unknown flag $1 (see --help)" >&2; exit 2 ;;
  esac
done

step() { printf '\n\033[1;34m== %s\033[0m\n' "$*"; }
note() { printf '   %s\n' "$*"; }
die()  { printf '\033[1;31mec2-setup: %s\033[0m\n' "$*" >&2; exit 1; }
confirm() {
  [ "$ASSUME_YES" = 1 ] && return 0
  read -r -p "$1 [y/N] " a; [ "$a" = y ] || [ "$a" = Y ]
}

[ "$(id -u)" = 0 ] && die "run as the normal login user (it sudos where needed)"
command -v sudo >/dev/null || die "sudo required"
[ "$(uname -m)" = x86_64 ] || die "x86_64 only: the Docker image pins umoci's amd64 release binary (don't use a Graviton instance)"

REPO_DIR="$MOUNT/darude"
DATA_DIR="$MOUNT/data"

# Managed installations must never fall back to the root disk, even
# when re-running setup without the flag after a failed unlock.
if [ -e /etc/darude-storage.json ] || [ "$ENCRYPTED" = 1 ]; then
  [ -z "$DEVICE" ] && [ "$WIPE" = 0 ] && [ "$MOUNT" = /srv/darude ] ||
    die "managed encryption is incompatible with --device, --wipe or a custom mount"
  sudo /usr/local/sbin/darude-storage verify ||
    die "encrypted storage unavailable (see deploy/encrypted-storage.md)"
  ENCRYPTED=1
fi

# ---- step 3 (chat)/prereq: base packages -----------------------------
step "base packages (git, docker, btrfs tools)"
sudo apt-get update -q
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q \
  git gh docker.io docker-compose-v2 btrfs-progs curl
if ! id -nG "$USER" | grep -qw docker; then
  sudo usermod -aG docker "$USER"
  note "added $USER to the docker group (takes effect next login; this run uses sudo)"
fi

# ---- the btrfs data volume -------------------------------------------
step "data volume at $MOUNT"
if mountpoint -q "$MOUNT"; then
  note "$MOUNT is already a mountpoint — leaving it alone"
elif [ -n "$DEVICE" ]; then
  [ -b "$DEVICE" ] || die "$DEVICE is not a block device (lsblk to find the EBS volume; nitro instances name it /dev/nvme1n1)"
  grep -q "^$DEVICE " /proc/mounts && die "$DEVICE is mounted — refusing"
  if sudo cryptsetup isLuks "$DEVICE" 2>/dev/null || [ "$(sudo blkid -p -s TYPE -o value "$DEVICE" || true)" = crypto_LUKS ]; then
    die "refusing to overwrite LUKS, use darude-storage instead"
  fi
  if sudo blkid -p "$DEVICE" >/dev/null 2>&1; then
    [ "$WIPE" = 1 ] || die "$DEVICE carries an existing filesystem/partition signature; pass --wipe if you really mean to destroy it"
    confirm "WIPE $DEVICE ($(lsblk -ndo SIZE "$DEVICE")) and format as btrfs?" || die "aborted"
  else
    confirm "format $DEVICE ($(lsblk -ndo SIZE "$DEVICE")) as btrfs?" || die "aborted"
  fi
  sudo mkfs.btrfs -f -L darude "$DEVICE"
  sudo mkdir -p "$MOUNT"
  if ! grep -q "LABEL=darude" /etc/fstab; then
    echo "LABEL=darude $MOUNT btrfs defaults,noatime,compress=zstd:3,nofail 0 0" | sudo tee -a /etc/fstab >/dev/null
    sudo systemctl daemon-reload
  fi
  sudo mount "$MOUNT"
  note "btrfs mounted at $MOUNT (noatime, zstd compression; in fstab with nofail)"
else
  sudo mkdir -p "$MOUNT"
  note "no --device: using $MOUNT on the root filesystem."
  note "Template clones fall back to byte copy (correct, just not instant);"
  note "re-run with --device /dev/nvmeXn1 after attaching a volume to upgrade."
fi
sudo chown "$USER:$USER" "$MOUNT"
mkdir -p "$DATA_DIR"

# ---- docker data-root on the big volume ------------------------------
# The image build is the box's largest disk consumer: cargo layers, the
# wave bundle + JRE tree, and the OCI blobs skopeo stages under the
# build container's /var/tmp ALL land in Docker's data-root. On a stock
# install that's /var/lib/docker on the small root EBS — the classic
# mid-build `skopeo: no space left on device` — while the data volume
# sits mostly empty. Point Docker at the mount when one is configured.
step "docker data-root"
if ! mountpoint -q "$MOUNT"; then
  note "$MOUNT is not a separate mount; leaving Docker's default data-root."
elif [ -f /etc/docker/daemon.json ] && grep -q '"data-root"' /etc/docker/daemon.json; then
  note "already configured: $(grep '"data-root"' /etc/docker/daemon.json | xargs)"
elif [ -f /etc/docker/daemon.json ]; then
  note "/etc/docker/daemon.json exists without data-root — not touching it."
  note "To move image storage yourself, add: \"data-root\": \"$MOUNT/docker\""
else
  sudo systemctl stop docker 2>/dev/null || true
  sudo mkdir -p "$MOUNT/docker" /etc/docker
  printf '{\n  "data-root": "%s/docker"\n}\n' "$MOUNT" | sudo tee /etc/docker/daemon.json >/dev/null
  sudo systemctl start docker 2>/dev/null || true
  note "docker data-root -> $MOUNT/docker. Existing images/build cache start"
  note "fresh there; reclaim the root volume with: sudo rm -rf /var/lib/docker"
fi

# ---- containerd root on the big volume -------------------------------
# Docker 29+ defaults to the containerd image store: image layers and
# snapshots live under containerd's OWN root (/var/lib/containerd), not
# Docker's data-root, so the step above alone still fills the root EBS
# with every build. Move containerd's root alongside it.
step "containerd root"
if ! mountpoint -q "$MOUNT"; then
  note "$MOUNT is not a separate mount; leaving containerd's default root."
elif [ -f /etc/containerd/config.toml ] && grep -q '^root *=' /etc/containerd/config.toml; then
  note "already configured: $(grep '^root *=' /etc/containerd/config.toml | xargs)"
elif [ -f /etc/containerd/config.toml ]; then
  note "/etc/containerd/config.toml exists without root — not touching it."
  note "To move image storage yourself, add at the top: root = \"$MOUNT/containerd\""
else
  sudo systemctl stop docker docker.socket containerd 2>/dev/null || true
  sudo mkdir -p "$MOUNT/containerd" /etc/containerd
  printf 'version = 3\nroot = "%s/containerd"\n' "$MOUNT" | sudo tee /etc/containerd/config.toml >/dev/null
  sudo systemctl start containerd docker 2>/dev/null || true
  note "containerd root -> $MOUNT/containerd. Existing images start fresh there;"
  note "reclaim the root volume with: sudo rm -rf /var/lib/containerd"
fi

# ---- step 4 (chat): the repo, on the CoW filesystem ------------------
step "repo at $REPO_DIR"
if [ -d "$REPO_DIR/.git" ]; then
  note "already cloned — leaving the working tree alone"
else
  # Private repo? Anonymous read fails; authenticate git through gh
  # (device flow — a one-time code you confirm in any browser) and
  # install gh as git's credential helper, which also covers every
  # later `git pull` in this checkout.
  if ! git ls-remote --exit-code "$REPO_URL" HEAD >/dev/null 2>&1; then
    case "$REPO_URL" in
      https://github.com/*)
        note "$REPO_URL isn't anonymously readable — authenticating via gh"
        if ! gh auth status --hostname github.com >/dev/null 2>&1; then
          [ "$ASSUME_YES" = 1 ] && die "private repo and gh is not logged in; run 'gh auth login --hostname github.com --git-protocol https --web' first, then re-run"
          gh auth login --hostname github.com --git-protocol https --web
        fi
        gh auth setup-git --hostname github.com
        git ls-remote --exit-code "$REPO_URL" HEAD >/dev/null 2>&1 \
          || die "still can't read $REPO_URL — does this GitHub account have access?"
        ;;
      *) die "can't read $REPO_URL (private? typo?) and it isn't github.com, so gh can't help — set up credentials for it and re-run" ;;
    esac
  fi
  git clone --branch "$BRANCH" "$REPO_URL" "$REPO_DIR"
fi

# ---- step 6 (chat): .env + the compose override ----------------------
step "deploy/.env"
ENV_FILE="$REPO_DIR/deploy/.env"
if [ -f "$ENV_FILE" ]; then
  note "exists — not touching it"
else
  sed -e "s/^DARUDE_SHELL_HOST=.*/DARUDE_SHELL_HOST=${HOST:-darude.example.com}/" \
      -e "s/^ACME_EMAIL=.*/ACME_EMAIL=${EMAIL:-you@example.com}/" \
      -e "s/^AWS_ACCESS_KEY_ID=.*/AWS_ACCESS_KEY_ID=${AWS_ACCESS_KEY_ID:-AKIA...}/" \
      -e "s|^AWS_SECRET_ACCESS_KEY=.*|AWS_SECRET_ACCESS_KEY=${AWS_SECRET_ACCESS_KEY:-...}|" \
      "$REPO_DIR/deploy/.env.example" > "$ENV_FILE"
  chmod 600 "$ENV_FILE"
  note "written from .env.example$( [ -n "${AWS_ACCESS_KEY_ID:-}" ] && echo " (AWS creds taken from your environment)" || echo " — edit it to add the Route 53 IAM creds" )"
fi

step "deploy/docker-compose.override.yml"
OVERRIDE="$REPO_DIR/deploy/docker-compose.override.yml"
if [ -f "$OVERRIDE" ]; then
  if [ "$ENCRYPTED" = 1 ] && ! grep -q 'DARUDE_STORAGE_STATUS: /run/darude-storage/status.json' "$OVERRIDE"; then
    die "add the encrypted storage override from deploy/encrypted-storage.md before continuing"
  fi
  note "exists — not touching it"
else
  cat > "$OVERRIDE" <<EOF
# Generated by ec2-setup.sh. Two jobs:
#
# 1. Bind-mount BOTH the data dir and the apps tree from $MOUNT so
#    grain-template clones (docs/grain-templates.md) are FICLONE
#    reflinks: source (apps/<x>/template/) and destination
#    (data/instances/<id>/state) must share one filesystem, which the
#    image-baked apps dir + a named volume never do. On a non-btrfs
#    $MOUNT this is still correct, just byte-copied.
#    Bonus: apps built on the host (scripts/build-apps.sh) appear in
#    the container without a rebuild.
#
# 2. Cap container log growth (the default json-file driver is
#    unbounded).
services:
  darude:
    logging: &darude-logging
      driver: json-file
      options:
        max-size: "50m"
        max-file: "3"
    volumes:
      - $DATA_DIR:/opt/darude/data
      - $REPO_DIR/apps:/opt/darude/apps
EOF
  if [ "$ENCRYPTED" = 1 ]; then
    cat >> "$OVERRIDE" <<'EOF'
      - /run/darude-storage:/run/darude-storage:ro
    environment:
      DARUDE_STORAGE_STATUS: /run/darude-storage/status.json
EOF
  fi
  cat >> "$OVERRIDE" <<'EOF'
  caddy:
    logging: *darude-logging
EOF
  note "written (bind mounts: $DATA_DIR, $REPO_DIR/apps + log rotation)"
fi

# ---- step 5 (chat): optional bridged-catalog build -------------------
if [ "$WITH_APPS" = 1 ]; then
  step "bridged app catalog (host toolchain + build-apps.sh)"
  note "this is the long pole: toolchain install, a release cargo build,"
  note "then every app's fetch.sh incl. sealed state templates (booted"
  note "once each under gVisor). Budget 30-60+ minutes on a t3.large."
  confirm "proceed?" || die "aborted (re-run with --with-apps later)"
  (cd "$REPO_DIR" && ./scripts/setup-ubuntu.sh)
  # rustup/corepack landed in this shell's PATH via ~/.cargo etc.
  # shellcheck disable=SC1091
  [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
  (cd "$REPO_DIR" && cargo build --release --manifest-path platformd-rs/Cargo.toml)
  (cd "$REPO_DIR" && ./scripts/build-apps.sh -y)
fi

# ---- step 7 (chat): build + launch -----------------------------------
if [ "$UP" = 1 ]; then
  step "docker compose build + up"
  grep -q "AKIA\.\.\." "$ENV_FILE" && die "deploy/.env still has placeholder AWS creds — Caddy's DNS-01 will fail. Edit it, then re-run with --up."
  grep -q "darude.example.com" "$ENV_FILE" && die "deploy/.env still has the example host — pass --host or edit it, then re-run with --up."
  (cd "$REPO_DIR/deploy" && sudo docker compose build && sudo docker compose up -d)
  note "waiting for the one-time admin setup URL (Caddy's first cert takes ~30-60s)..."
  for _ in $(seq 1 60); do
    TOKEN_URL=$(cd "$REPO_DIR/deploy" && sudo docker compose logs darude 2>/dev/null \
      | grep -oE 'https?://[^ ]*/setup\?token=[A-Za-z0-9_-]+' | tail -1) || true
    [ -n "$TOKEN_URL" ] && break
    sleep 2
  done
fi

# ---- the part that stays manual --------------------------------------
step "done — remaining AWS-console checklist"
H=${HOST:-darude.example.com}
cat <<EOF
   [ ] Elastic IP attached to this instance
   [ ] Security group: 80/443 open, 22 from your IP only
   [ ] Route 53, in the parent zone:
         $H.    A  <elastic-ip>
         *.$H.  A  <elastic-ip>
   [ ] IAM user for Caddy DNS-01 (policy in deploy/README.md step 4A),
       creds in $ENV_FILE
EOF
if [ "$UP" = 1 ] && [ -n "${TOKEN_URL:-}" ]; then
  echo
  note "create your admin account: $TOKEN_URL"
elif [ "$UP" = 1 ]; then
  echo
  note "setup URL not seen yet — watch: (cd $REPO_DIR/deploy && sudo docker compose logs -f darude)"
else
  echo
  note "when the checklist is done: re-run with --up, or:"
  note "  cd $REPO_DIR/deploy && sudo docker compose build && sudo docker compose up -d"
fi
