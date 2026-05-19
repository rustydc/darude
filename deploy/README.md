# Hosted Darude on AWS

End-to-end recipe: one EC2 box, Docker Compose, Caddy with automatic
wildcard TLS via Route 53. About 30 minutes start to finish.

## What you'll have at the end

```
https://darude.example.com/             ← shell (login, admin, audit)
https://wave-xxxxxxxx.darude.example.com/   ← Apache Wave grain
https://basic-chat-xxxxxxxx.darude.example.com/   ← chat grain
https://collab-notes-xxxxxxxx.darude.example.com/  ← Java notes grain
```

Each grain on its own subdomain (cookie isolation), TLS-terminated by
Caddy, reverse-proxied to one Darude container that runs every app under
bubblewrap.

## Step 1 — Route 53

Hosted zone for the parent of your shell host (e.g. `example.com`, or a
dedicated `darude.example.com` zone).

Two A records, both pointing at the EC2 Elastic IP you'll create:

```
darude.example.com.       A   54.x.x.x
*.darude.example.com.     A   54.x.x.x
```

Wildcard is required so each grain subdomain resolves. Use `CNAME *` if
your DNS provider prefers, but Route 53 wildcard A is fine.

## Step 2 — IAM user for Caddy DNS-01

Caddy needs to write TXT records under the zone to satisfy ACME's
DNS-01 challenge (the only way to get a wildcard cert).

Create an IAM user `darude-caddy-dns`, programmatic access, attach this
policy (replace `Z000000000ABCDEF` with your hosted-zone ID):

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

Save the access key + secret; they go in `.env`.

## Step 3 — EC2

- Ubuntu 24.04 LTS AMI, **t3.medium** (4 GB) or bigger. Wave's JVM
  alone uses ~1.5 GB; chat + provider + enforcer add ~300 MB.
- 20 GB gp3 EBS.
- Elastic IP allocated and attached (so the Route 53 records survive
  reboots).
- Security group: 80, 443 inbound from 0.0.0.0/0; 22 from your IP.
- Default kernel parameters on Ubuntu 24.04 already permit unprivileged
  user namespaces, which bwrap needs.

SSH in, install Docker + Docker Compose plugin:

```sh
sudo apt-get update
sudo apt-get install -y docker.io docker-compose-v2 git
sudo usermod -aG docker $USER
exit && ssh back in   # so the docker group sticks
```

## Step 4 — Build & run

```sh
git clone https://github.com/rustydc/darude.git darude
cd darude/deploy
cp .env.example .env
$EDITOR .env   # fill in DARUDE_SHELL_HOST, AWS creds, ACME email,
               # optionally OPENAI_API_KEY (else leave DARUDE_FAKE_OPENAI=1)
sudo docker compose build      # ~3-5 min; downloads Wave bundle inside the build
sudo docker compose up -d
```

First boot logs (`sudo docker compose logs -f darude`) will print a
one-time setup URL:

```
platformd: no admin yet. Visit:
  https://darude.example.com/setup?token=<long-token>
```

Visit it, create the admin account, and you're in.

## Step 5 — sanity checks

```sh
# Shell:
curl -fsS https://darude.example.com/healthz
# → {"ok": true}

# In the shell's instances tab, click "open" on the seeded basic-chat
# grain. URL will be https://basic-chat-xxxxxxxx.darude.example.com/.
# The handoff dance bounces you back to the shell once for cookie
# minting, then you land in the chat.

# Install Wave (admin only, via /api/apps; the shell UI doesn't yet
# expose this — use curl from the host or your laptop):
curl -X POST -H 'content-type: application/json' \
     -b cookies.txt \
     --data '{"appDir":"apps/wave"}' \
     https://darude.example.com/api/apps
```

## Troubleshooting

- **"app not serving http yet" 502 immediately after install** — the
  app is still booting. Wave takes 5–10s; the supervisor signals ready
  only when `start.sh` has confirmed `127.0.0.1:9898` is responding.

- **bwrap errors at startup like `setting up uid map: write...`** —
  the kernel is blocking unprivileged user namespaces. On the host:
  `sudo sysctl -w kernel.unprivileged_userns_clone=1` and add that
  line to `/etc/sysctl.d/99-darude.conf`. Required on some Debian
  images; Ubuntu 24.04 has it on by default.

- **Caddy can't get a cert** — check `docker compose logs caddy` for
  `route53` errors. The IAM key needs `route53:ChangeResourceRecordSets`
  on the specific zone, and the zone must be authoritative for
  `darude.example.com` (delegation set right at the parent).

## Security caveat for a public-facing demo

By default the platform requires admins to create accounts; share-links
are how you invite people. **Do not enable `allowSignup` on a public
link** if you have a real OpenAI key — anyone who clicks gets a chat
grain that calls your key. Either:

- Keep `DARUDE_FAKE_OPENAI=1`, or
- Invite people via direct shares only (`/api/instances/<id>/share` with
  their handle, no signup-via-link), or
- Wire the enforcer's `budgetTokens` to a real persistent budget (not
  done yet; it currently lives in-memory per restart).
