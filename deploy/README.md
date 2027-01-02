# Hosted Darude on AWS

End-to-end recipe: one EC2 box, Docker Compose, your choice of TLS
strategy. About 30 minutes start to finish.

Two paths for TLS termination:

- **Option A: all-in-one.** Build a Caddy container alongside Darude;
  Caddy obtains a wildcard cert via Route 53 DNS-01 and proxies into
  Darude. No extra moving parts on the host.
- **Option B: bring-your-own LE.** You already run Let's Encrypt on
  this box (certbot, an existing Caddy/nginx, etc.) and you have or
  can issue a wildcard cert for `*.darude.example.com`. Skip the
  Caddy container; an nginx vhost forwards to Darude on a loopback
  port. Reuses your cert-issuance pipeline.

Same Darude image either way. Decide TLS path, then follow the
matching Step 4 below.

## What you'll have at the end

```
https://darude.example.com/             ← shell (login, admin, audit)
https://wave-xxxxxxxx.darude.example.com/        ← Apache Wave grain
https://basic-chat-xxxxxxxx.darude.example.com/  ← chat grain
https://photoprism-xxxxxxxx.darude.example.com/  ← photo library grain
```

Each grain on its own subdomain (cookie isolation), TLS-terminated
either by Caddy (Option A) or by your existing reverse proxy
(Option B), then forwarded to one Darude container that runs every
app under bubblewrap.

## Step 1 — Route 53 records

Hosted zone for the parent of your shell host (e.g. `example.com`, or
a dedicated `darude.example.com` zone).

Two A records pointing at the EC2 Elastic IP:

```
darude.example.com.       A   54.x.x.x
*.darude.example.com.     A   54.x.x.x
```

Wildcard is required so each grain subdomain resolves.

## Step 2 — Wildcard cert situation

**The key constraint: wildcards are one level deep.** A cert for
`*.example.com` covers `chat.example.com` but **not**
`<slug>.darude.example.com`. You need a wildcard at the right depth.

If you already have a wildcard like `*.example.com` and want
grains directly under it (e.g. `darude-xxxx.example.com`), that
works — but slugs become subdomains of your apex, mixing with any
other services you run there.

For isolation, issue `*.darude.example.com` via DNS-01:

- **Option A** does this for you via the Caddy container.
- **Option B** assumes you already have it (or you'll add it to
  your existing certbot via `--dns-route53` — same IAM perms as
  Option A).

## Step 3 — EC2

- Ubuntu 24.04 LTS AMI, **t3.medium** (4 GB) or bigger. Wave's JVM
  uses ~1.5 GB; chat + providers + router add ~300 MB. Grains
  hibernate after an hour idle by default
  (`DARUDE_HIBERNATE_IDLE_SECS`), so RAM scales with *concurrently
  active* grains, not the total catalog.
- 20 GB gp3 EBS.
- Elastic IP attached.
- Security group: 80/443 inbound; 22 from your IP.
- Ubuntu 24.04 kernels allow unprivileged user namespaces by
  default (runsc — the default gVisor grain tier — and crun both
  need them).

```sh
sudo apt-get update
sudo apt-get install -y docker.io docker-compose-v2 git
sudo usermod -aG docker $USER
exit && ssh back in   # so the docker group sticks
```

### Or: script the host half (`deploy/ec2-setup.sh`)

For encrypted storage, follow [LUKS2 setup and recovery](encrypted-storage.md)
**before** formatting a data volume. Use `--encrypted` with a prepared disk.
The plain `--device` example below creates an unencrypted Btrfs filesystem.

Everything from here through Step 5 — minus the AWS-console clicks —
is automated by one idempotent script. It installs Docker, clones the
repo, scaffolds `.env`, writes a compose override, and (optionally)
formats a dedicated **btrfs volume** and builds the bridged app
catalog on it:

```sh
# public repo:
curl -fsSLO https://raw.githubusercontent.com/rustydc/darude/main/deploy/ec2-setup.sh
# private repo — bootstrap through gh instead (device-flow login):
sudo apt-get update && sudo apt-get install -y gh
gh auth login --hostname github.com --git-protocol https --web
gh api -H "Accept: application/vnd.github.raw" \
    repos/rustydc/darude/contents/deploy/ec2-setup.sh > ec2-setup.sh

bash ec2-setup.sh --host darude.example.com --email you@example.com \
                  --device /dev/nvme1n1 --with-apps --up
```

Run `--help` for all flags. On a private repo the script reuses the
gh login for the clone (`gh auth setup-git` installs gh as git's
credential helper, so later `git pull`s work too); if gh isn't logged
in yet it starts the device-flow login itself. The btrfs volume (`--device`, a second gp3
EBS volume) is what makes **grain-template clones copy-on-write**:
`clone_dir` reflinks (`FICLONE`) only when the shipped
`apps/<x>/template/` dir and `data/instances/` share a filesystem, and
in the stock compose topology (image-baked apps dir + named volume)
they never do — clones silently fall back to byte copy. The generated
`docker-compose.override.yml` bind-mounts both from the btrfs mount,
which also means apps built on the host show up in the container
without an image rebuild, and adds container log rotation. Without
`--device` everything still works; clones are just byte copies
(tens of MB — the multi-second win of templates is skipped init work,
which you get on any filesystem; see `docs/grain-templates.md`).

`--with-apps` runs `scripts/setup-ubuntu.sh` + `scripts/build-apps.sh`
on the host to build the bridged catalog (miniflux, forgejo, grist,
hedgedoc, …) and seal their state templates — the Docker image itself
only ships Wave and the first-party grains, and the
template builds boot each grain once under gVisor, which can't happen
inside `docker build`.

## Step 4A — all-in-one (Caddy + DNS-01)

Best if you're not already running an LE pipeline on this box.

Create an IAM user `darude-caddy-dns` with this policy (replace
`Z000000000ABCDEF` with your hosted-zone ID):

```json
{
  "Version": "2012-10-17",
  "Statement": [
    { "Effect": "Allow", "Action": "route53:ListHostedZonesByName", "Resource": "*" },
    { "Effect": "Allow", "Action": "route53:GetChange", "Resource": "*" },
    { "Effect": "Allow",
      "Action": [
        "route53:ListResourceRecordSets",
        "route53:ChangeResourceRecordSets"
      ],
      "Resource": "arn:aws:route53:::hostedzone/Z000000000ABCDEF" }
  ]
}
```

Then:

```sh
# Skip the clone if you already have a checkout (ec2-setup.sh puts one
# at /srv/darude/darude) — cloning from INSIDE it nests a second copy.
[ -d ~/darude/.git ] || git clone https://github.com/rustydc/darude.git ~/darude
cd ~/darude/deploy
cp .env.example .env
$EDITOR .env   # fill in DARUDE_SHELL_HOST, AWS creds, ACME email
               # (LLM keys are entered per-grain via the web UI after launch)
sudo docker compose build     # ~40 min cold (the Rust workspace); a few
                              # minutes on rebuilds — dependencies are a
                              # cached layer (cargo-chef), as is the Wave
                              # bundle download
sudo docker compose up -d
```

Caddy will issue the wildcard cert on first start (DNS-01 takes
~30s). Watch `sudo docker compose logs -f caddy`.

## Step 4B — bring-your-own Let's Encrypt

Best if you already run LE on this box and have (or can issue) a
wildcard for `*.darude.example.com`.

```sh
# Skip the clone if you already have a checkout (ec2-setup.sh puts one
# at /srv/darude/darude) — cloning from INSIDE it nests a second copy.
[ -d ~/darude/.git ] || git clone https://github.com/rustydc/darude.git ~/darude
cd ~/darude/deploy
cp .env.example .env
$EDITOR .env   # DARUDE_SHELL_HOST only (LLM keys are entered per-grain
               # via the web UI after launch). AWS creds and ACME_EMAIL
               # are unused in this mode.
sudo docker compose -f docker-compose.no-tls.yml build
sudo docker compose -f docker-compose.no-tls.yml up -d
```

Darude is now on `127.0.0.1:7777`. Wire it into your existing nginx:

```sh
sudo cp nginx-darude.conf /etc/nginx/sites-available/darude
$EDITOR /etc/nginx/sites-available/darude
  # - replace darude.example.com with your actual shell host (3 places)
  # - replace the ssl_certificate paths with your wildcard cert
  # - confirm the WebSocket map exists in nginx.conf
sudo ln -s ../sites-available/darude /etc/nginx/sites-enabled/darude
sudo nginx -t && sudo systemctl reload nginx
```

The `nginx-darude.conf` snippet covers both the shell apex AND the
grain wildcard in one server block — both go to `127.0.0.1:7777`,
Darude routes internally by Host header.

## Step 5 — first-run setup (either option)

```sh
sudo docker compose logs -f darude    # or -f docker-compose.no-tls.yml
# → platformd: no admin yet. Visit:
# →   https://darude.example.com/setup?token=<long-token>
```

Click the URL, create the admin account, you're in. The seeded
basic-chat grain auto-provisions for your account; "open" it from
the instances tab.

## Step 6 — sanity checks

```sh
curl -fsS https://darude.example.com/healthz
# → {"ok": true}

# Install Wave (admin only):
curl -X POST -H 'content-type: application/json' \
     -b cookies.txt \
     --data '{"appDir":"apps/wave"}' \
     https://darude.example.com/api/apps
```

## Troubleshooting

- **"app not serving http yet" 502 immediately after install** —
  the app is still booting. Wave takes 5–10s; readiness fires only
  after `start.sh` confirms the JVM is listening on `:9898`.

- **Grain launches die creating user namespaces** (permission
  errors from runsc/crun at clone time) — the kernel is blocking
  unprivileged user namespaces. On the host:
  `sudo sysctl -w kernel.unprivileged_userns_clone=1` and add that
  line to `/etc/sysctl.d/99-darude.conf`. Ubuntu 24.04 has it on
  by default; some Debian images don't.

- **Host-side grain/template build dies instantly at runsc launch**
  (`child exited … status=ExitStatus(unix_wait_status(32768))`,
  "never became ready") — Ubuntu ≥ 23.10 gates unprivileged userns
  behind AppArmor (`kernel.apparmor_restrict_unprivileged_userns=1`
  on 24.04), and the hand-installed runsc has no profile granting
  `userns`. `scripts/setup-ubuntu.sh` now installs
  `/etc/apparmor.d/runsc`; re-run it (or copy that profile stanza)
  and retry. Doesn't affect the Docker deploy (`privileged: true`)
  or GitHub CI runners (restriction disabled there).

- **(Option A) Caddy can't get a cert** — check
  `docker compose logs caddy` for `route53` errors. The IAM key
  needs `route53:ChangeResourceRecordSets` on the specific zone,
  and Route 53 must be authoritative for the zone.

- **(Option B) "no such grain" / 404 from nginx** — confirm
  your nginx vhost includes BOTH `darude.example.com` AND
  `*.darude.example.com` in `server_name`. The wildcard is what
  routes grain subdomains.

- **(Option B) 502 from nginx, Darude container healthy** —
  confirm the vhost passes the browser's Host header through
  (`proxy_set_header Host $host`): Darude routes grains by Host, and
  a proxy that rewrites it to `127.0.0.1:7777` breaks every grain
  subdomain. (There is no trust-the-proxy switch; `X-Forwarded-*` are
  not read.)

## Security caveat for a public-facing demo

By default the platform requires admins to create accounts;
share-links are how you invite people. **Do not enable
`allowSignup` on a public link** if you have a real OpenAI key —
anyone who clicks gets a chat grain that calls your key. Either:

- Use the key-free **llm-fake** app for anything public (launch a
  chat wired to llm-fake from the shell), or
- Invite people via direct shares only (`/api/instances/<id>/share`
  with their handle, no signup-via-link), and
- Set hard spend limits on the OpenAI/Anthropic dashboards. The
  bundled llm-enforcer is no longer part of the agent's default
  wiring (its ledger is in-memory and resets on every
  restart/hibernation — unfinished design); it remains in the
  catalog as a standalone package you can powerbox between a chat
  and the router for a best-effort soft cap.

### Optional UDP ingress for Relay calls

Use the [UDP ingress guide](../docs/udp-ingress.md) to choose a public IP,
reserve a UDP range and approve the Relay media slot. Include
`-f docker-compose.yml -f docker-compose.udp.yml` in the Compose command
when enabling UDP. The base deployment publishes no grain UDP ports.
