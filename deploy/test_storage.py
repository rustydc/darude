"""Exercise deployment without touching a disk, systemd, IMDS or KMS."""
import base64
import importlib.machinery
import importlib.util
import json
from pathlib import Path
import shutil
import tempfile
import unittest
from unittest.mock import Mock, patch

loader = importlib.machinery.SourceFileLoader("storage", str(Path(__file__).with_name("darude-storage")))
storage = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
loader.exec_module(storage)
ARN = "arn:aws:kms:us-west-2:123456789012:key/1234"
DISK = Path("/dev/test-only")
SECRET = "example recovery passphrase only"
KEY = bytes(range(32))


class StorageTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.config = root / "config"
        for attr, obj in {
            "CONFIG": self.config, "MOUNT": root / "mount", "MAPPER": root / "mapper",
            "STATUS": root / "status", "SYSTEMD": root, "HELPER": root / "helper",
        }.items():
            self.enterContext(patch.object(storage, attr, obj))

    def test_refuse_nonblank_devices(self):
        with patch.object(Path, "is_block_device", return_value=True), patch.object(storage, "run") as run:
            for field, value in (("type", "part"), ("children", [{}]), ("ro", True),
                                 ("mountpoints", ["/"]), ("mountpoints", ["[SWAP]"]), ("ro", False)):
                row = {"type": "disk", "mountpoints": [None], "ro": False, field: value}
                run.side_effect = [json.dumps({"blockdevices": [row]}), b"crypto_LUKS"]
                with self.assertRaises(RuntimeError):
                    storage.check_blank(DISK)

    def test_wrong_mount(self):
        storage.MOUNT.mkdir()
        config = {"uuid": "faa64dcb-0d40-4cfa-81d3-43b906e9887e", "unlock": "kms"}
        dm_id = b"CRYPT-LUKS2-faa64dcb0d404cfa81d343b906e9887e-darude"
        with patch.object(storage, "run") as run:
            run.return_value = b"CRYPT-LUKS2-wrong-darude"
            with self.assertRaises(RuntimeError):
                storage.verify(config)
            run.side_effect = [dm_id, b"/dev/other ext4 /"]
            with self.assertRaises(RuntimeError):
                storage.verify(config)
            storage.MAPPER.touch()
            run.side_effect = [dm_id, f"{storage.MAPPER} btrfs /".encode()]
            result = storage.verify(config)
            self.assertEqual(result["device"], storage.MOUNT.stat().st_dev)
            self.assertEqual(result["unlock"], "kms")

    def test_service_gates_both_daemons(self):
        with patch.object(storage, "run"):
            storage.install_service()
        for service in ["containerd", "docker"]:
            dropin = storage.SYSTEMD / (service + ".service.d") / "darude-storage.conf"
            self.assertIn("Requires=darude-storage.service", dropin.read_text())
            self.assertIn(f"ExecStartPre={storage.HELPER} verify", dropin.read_text())

    def prepare(self, runner):
        self.enterContext(patch.object(storage, "run", side_effect=runner))
        self.enterContext(patch.object(storage, "check_blank"))
        self.enterContext(patch.object(storage, "install_service"))
        self.enterContext(patch.object(storage, "check_mapping"))
        self.enterContext(patch("shutil.which", return_value="yes"))
        self.enterContext(patch("getpass.getpass", return_value=SECRET))
        self.enterContext(patch("builtins.input", return_value=str(DISK)))

    def test_tpm_enrollment_and_headless_boot(self):
        calls = []

        def handle(*args, data=b"", pass_fds=()):
            self.assertNotIn(SECRET, str(args))
            self.assertNotEqual(args[0], "aws")
            if args[0] == "systemd-cryptenroll":
                self.assertEqual(Path(args[1].split("=", 1)[1]).read_bytes(), SECRET.encode())
                self.assertIn("--tpm2-pcrs=7", args)
            calls.append(args)

        self.prepare(handle)
        exists = Path.exists
        with patch.object(Path, "exists", lambda p: str(p) == "/dev/tpmrm0" or exists(p)):
            storage.provision(DISK, None)
        self.assertIn("systemd-cryptenroll", [c[0] for c in calls])
        self.assertIn("tpm2-device=auto,headless=yes", next(c for c in calls if c[0] == storage.CRYPTSETUP))
        self.assertEqual(json.loads(self.config.read_bytes())["unlock"], "tpm2")

    def test_kms_denial_precedes_format(self):
        runner = Mock(side_effect=[self.kms_result(), RuntimeError("denied")])
        self.prepare(runner)
        with self.assertRaisesRegex(RuntimeError, "denied"):
            storage.provision(DISK, ARN)
        self.assertEqual([c.args[2] for c in runner.call_args_list], ["generate-data-key", "decrypt"])
        self.assertFalse(self.config.exists())

    def kms_result(self):
        return json.dumps({"KeyId": ARN, "Plaintext": base64.b64encode(KEY).decode(),
                           "CiphertextBlob": base64.b64encode(b"wrapped").decode()})

    def test_kms_context_and_key_slots(self):
        self.check_slots(False)

    @unittest.skipUnless(shutil.which("cryptsetup"), "optional cryptsetup file test")
    def test_luks_regular_file(self):
        self.check_slots(True)

    def check_slots(self, real):
        image = self.config.with_name("test.img")
        with image.open("xb") as file:
            file.truncate(32 * 1024 * 1024)
        execute = storage.run
        contexts, calls = [], []

        def handle(*args, data=b"", pass_fds=()):
            self.assertNotIn(SECRET, str(args))
            if args[0] == "aws":
                contexts.append(args[args.index("--encryption-context") + 1])
                if args[2] == "decrypt":
                    self.assertEqual(data, b"wrapped")
                return self.kms_result()
            if args[0] != "cryptsetup":
                return b""
            calls.append(args[1])
            if args[1] == "open" and "--test-passphrase" not in args:
                self.assertEqual(data, KEY)
                args = ("cryptsetup", "open", "--test-passphrase", "--key-file=-", image)
            else:
                self.assertEqual(data, SECRET.encode())
                args = tuple(image if arg == DISK else arg for arg in args)
                if args[1] in ("luksFormat", "luksAddKey"):
                    args += ("--pbkdf-memory", "32768", "--iter-time", "100")
            if real:
                return execute(*args, data=data, pass_fds=pass_fds)

        self.prepare(handle)
        storage.provision(DISK, ARN)
        self.assertEqual(calls, ["luksFormat", "open", "luksAddKey", "open"])
        config = json.loads(self.config.read_bytes())
        self.assertEqual(set(config), {"uuid", "unlock", "key_arn", "wrapped"})
        self.assertEqual(contexts, ["Purpose=darude-storage,LuksUUID=" + config["uuid"]] * 3)
        self.assertEqual(base64.b64decode(config["wrapped"]), b"wrapped")


if __name__ == "__main__":
    unittest.main()
