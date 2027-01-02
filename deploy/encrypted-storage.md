# Encrypted storage and recovery

For a dedicated Ubuntu 24.04 host, put `/srv/darude` on one LUKS2 device with
Btrfs inside. Grain templates and state retain copy-on-write clones. Grain
state, managed volumes, upload staging, rollback data and the control database
are encrypted at rest when they live on that filesystem. No app changes or
per-user passwords are needed. Grain sharing, scheduled work and agent access
continue to use the same capabilities.

This protects detached disks and block snapshots. A running host with the
device unlocked can read the data. Protect the root disk, swap, crash dumps,
external mounts, logs, file-level backups and client caches separately.
Enable EBS encryption as well. On EC2, require IMDSv2 with a response hop
limit of 1 and deny container and grain network access to instance metadata.
Use a dedicated host. The storage dependency applies to **all** Docker and
containerd workloads on it.

## Choose an unlock provider

**EC2.** Use a customer-managed symmetric AWS KMS key in the instance region.
The host uses the AWS CLI v2 and the instance profile. It ignores DNS credentials,
user profiles and environment credentials. No Secrets Manager entry is needed.
KMS generates a random 32-byte LUKS unlock key. Only the wrapped ciphertext,
key ARN, provider and LUKS UUID go in the root-only `/etc/darude-storage.json`.
The LUKS volume key stays under cryptsetup's management. Neither Darude nor
Caddy needs KMS credentials.

Allow the instance role through the KMS key policy. An example IAM statement
for initial setup follows. Replace the ARN with your actual key ARN.

```json
{
  "Effect": "Allow",
  "Action": ["kms:GenerateDataKey", "kms:Decrypt"],
  "Resource": "arn:aws:kms:us-east-1:123456789012:key/00000000-0000-0000-0000-000000000000",
  "Condition": {
    "StringEquals": {
      "kms:EncryptionContext:Purpose": "darude-storage"
    }
  }
}
```

After provisioning, remove `kms:GenerateDataKey` and add the printed UUID
as `kms:EncryptionContext:LuksUUID` alongside `Purpose` under `StringEquals`.
Only `kms:Decrypt` is needed on boot. Use the same restrictions for any
direct key policy grants. KMS must be reachable at boot, via a VPC endpoint
or HTTPS. The UUID and purpose are public context and can appear in CloudTrail.
Rotating the backing material of the same KMS key preserves decryption of
older ciphertext. Keep the original key enabled.

**Local TPM 2.0.** Use `--tpm2` instead of `--kms-key ARN` with
`systemd-cryptenroll` and `systemd-cryptsetup` installed. This enrolls a
TPM token bound to PCR 7. Use Secure Boot and keep the recovery passphrase
accessible before changing firmware, Secure Boot settings or hardware.
Automatic unlock protects a removed disk. Someone who can boot the intact
machine may still unlock it.

## Provision a new host

1. Start with a **new, blank, whole disk**. Verify its serial against the EBS
   volume ID. Formatting is destructive. The helper rejects recognized
   signatures, read-only devices, partitions, active mounts and nonempty
   mount directories. Signature checks cannot detect every kind of data.
   There is no force option or in-place conversion.
2. From a trusted checkout outside `/srv/darude`, install the dependencies.
   For KMS, first install AWS CLI v2 system-wide so root and systemd can run it.
   For TPM, install the systemd cryptsetup tools for your distribution.

```sh
sudo apt-get update
sudo apt-get install -y cryptsetup btrfs-progs dmsetup python3
lsblk -o NAME,SERIAL,SIZE,TYPE,FSTYPE,MOUNTPOINTS
sudo deploy/darude-storage init /dev/nvme1n1 --kms-key "$KMS_KEY_ARN"
# TPM alternative on a different host
# sudo deploy/darude-storage init /dev/nvme1n1 --tpm2
```

3. Enter a unique, randomly generated recovery passphrase of at least
   24 characters and confirm the device name. Store the passphrase offline,
   apart from the disk and its snapshots. The helper tests this independent
   slot before enrolling and opening the automatic slot. Save the configuration
   file and a `cryptsetup luksHeaderBackup` securely off-host. Header backups
   can reactivate older key slots, so protect and renew them after changes.
4. Finish the [host setup](README.md) with `--encrypted`. Leave out `--device`
   and `--wipe`. Never add a second mount entry for this disk to `/etc/fstab`.

```sh
sudo /usr/local/sbin/darude-storage verify
bash deploy/ec2-setup.sh --encrypted --host darude.example.com --email you@example.com
```

5. Review `deploy/.env` and the Compose override in the new checkout.
   Follow the deployment guide to build and start. Reboot once with the
   reduced role, verify the mount and check **Administration → Storage**.
   Rehearse recovery before relying on the host.

For an existing installation, take and verify a full backup, prepare a fresh
encrypted host and stop writers before the final copy. Preserve the entire
data directory including its SQLite files, permissions, numeric ownership,
volumes and app paths. Keep the original offline until a restore and reboot
are verified. A grain export alone omits the platform database and linked
volumes. Older plaintext disks and backups remain sensitive.

## Boot and recovery

`darude-storage.service` opens the mapper, verifies the LUKS2 UUID and Btrfs
mount, and publishes a non-secret boot and filesystem record in `/run`.
Docker and containerd require this service and verify the mount on each start.
The generated Compose override also passes the following settings to Darude.
For a custom override, merge these into the existing service.

```yaml
services:
  darude:
    environment:
      DARUDE_STORAGE_STATUS: /run/darude-storage/status.json
    volumes:
      - /srv/darude/data:/opt/darude/data
      - /run/darude-storage:/run/darude-storage:ro
```

Darude checks the boot ID and data filesystem against the host record before
opening SQLite. The admin view repeats this check on demand. It trusts the
host, cannot attest to every nested mount and reports unmanaged hosts as
unverified. Never remove the guard to resolve an unlock error.

If automatic unlock fails, inspect `journalctl -u darude-storage.service`.
Fix IAM, networking or TPM enrollment and retry the service. For emergency
access with the recovery passphrase, verify the UUID against your saved
configuration and open the **existing** volume manually.

```sh
sudo cryptsetup open --type luks2 /dev/disk/by-uuid/"$LUKS_UUID" darude
sudo systemctl restart darude-storage.service
sudo /usr/local/sbin/darude-storage verify
sudo systemctl start containerd docker
```

If the mapper already exists, skip the first command. On a replacement
host, restore the root-owned configuration with mode 0600 and use
`sudo deploy/darude-storage install-service` to install the helper and units.
Manual access lasts until the mapping closes. Fix automatic access before
rebooting. Test the passphrase with `cryptsetup open --test-passphrase`
against the backing disk. Never repeat `init` on a formatted disk.

## Portable grain backups

In **Grain details → Back up data**, use a unique passphrase or an age X25519
public key (`age1…`). Keep the corresponding secret offline. The optional
app package is bundled inside the encrypted archive. **Restore backup** accepts
`.grain.age` and legacy `.grain.tgz` files. Darude uses the supplied credential
on the server. Use HTTPS and disable request-body logging and plaintext proxy
spooling. To keep your private key off the server, decrypt locally and upload
the resulting legacy archive from protected storage.

```sh
age-keygen -o identity.txt
age-keygen -y identity.txt
age --decrypt -i identity.txt example.grain.age | tar -tzf -
```

For automation, replace the former plaintext `GET /api/instances/:id/backup`
with an authenticated `POST` to the same URL. Send JSON with exactly one field,
`recipient` or `passphrase`. Add `?package=1` for the immutable app package.
The response is a binary age file containing the gzip tar stream. The
standalone app package download contains code only and is unchanged.

For `POST /api/instances/:id/restore` send multipart form data with
`passphrase` or `identity` (one `AGE-SECRET-KEY-…`) first, then the `backup`
file. Legacy restores take the raw gzip body. The owner or administrator must
authorize either operation. Restore verifies the complete encrypted stream and
backup metadata in scratch space before pausing the grain. Only restore
trusted backups. Encryption does not authenticate the sender.
