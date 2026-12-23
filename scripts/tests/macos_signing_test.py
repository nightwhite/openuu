"""Check certificate pinning and the signing order without using a developer's keychain."""
import hashlib
from pathlib import Path
import plistlib
import runpy
import ssl
import subprocess
import tempfile
import unittest
from unittest.mock import patch


signing = runpy.run_path(str(Path(__file__).resolve().parents[2] / "apps/macos/scripts/sign-macos.py"))
identity = signing["signing_identity"]
LEAF = b"synthetic certificate"
PIN = hashlib.sha1(LEAF).hexdigest().upper()
KEYCHAIN = f'  1) {PIN} "Test"\n{ssl.DER_cert_to_PEM_cert(LEAF)}'


class MacSigningTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.pin = self.root / "identity"

    def test_unconfigured_runner_preserves_explicit_and_ad_hoc_modes(self):
        self.assertEqual(identity(self.pin, None), ("-", False))
        self.assertEqual(identity(self.pin, "explicit"), ("explicit", False))

    def test_local_pin_is_enforced(self):
        self.pin.write_text(PIN.lower() + "\n")
        with patch.object(subprocess, "check_output", return_value=KEYCHAIN), \
                patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 0)):
            self.assertEqual(identity(self.pin, None), (PIN, True))
            self.assertEqual(identity(self.pin, PIN), (PIN, True))
            for override in ["-", "CD" * 20]:
                with self.assertRaises(SystemExit):
                    identity(self.pin, override)
        with patch.object(subprocess, "check_output", return_value='  0 valid identities found\n'):
            with self.assertRaises(SystemExit):
                identity(self.pin, None)

    def test_revoked_or_unconfirmed_certificate_stops_signing(self):
        self.pin.write_text(PIN)
        with patch.object(subprocess, "check_output", return_value=KEYCHAIN), \
                patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 1)) as verify:
            with self.assertRaisesRegex(SystemExit, "revoked"):
                identity(self.pin, None)
        self.assertEqual(verify.call_args.args[0][-4:], ["-R", "ocsp", "-R", "require"])

    def test_certificate_missing_from_the_export_stops_with_an_explanation(self):
        self.pin.write_text(PIN)
        with patch.object(subprocess, "check_output", return_value=f'  1) {PIN} "Test"\n'):
            with self.assertRaisesRegex(SystemExit, "could not be exported"):
                identity(self.pin, None)

    def test_bad_pin_cannot_enable_ad_hoc_signing(self):
        for value in ["", "-", PIN + "\n" + PIN]:
            self.pin.write_text(value)
            with self.assertRaises(SystemExit):
                identity(self.pin, None)
        self.pin.unlink()
        self.pin.symlink_to(self.root / "missing")
        with self.assertRaises(SystemExit):
            identity(self.pin, None)

    def test_each_helper_has_its_own_identifier_and_only_gui_gets_entitlements(self):
        app = self.root / "OpenUU.app"
        binaries = app / "Contents/MacOS"
        binaries.mkdir(parents=True)
        (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
            "CFBundleIdentifier": "dev.openuu.app", "CFBundleExecutable": "openuu",
        }))
        for name in ["openuu", "openuu-hostd", "openuu-bridge-host", "openuu-helper"]:
            (binaries / name).touch()
        with patch.object(subprocess, "run") as run:
            signing["sign_app"](app, self.root / "main.entitlements", PIN, True)
        calls = [c.args[0] for c in run.call_args_list]
        signed = [args for args in calls if "--sign" in args]
        self.assertEqual([args[args.index("--identifier") + 1] for args in signed], [
            "dev.openuu.hostd", "dev.openuu.bridge-host", "dev.openuu.helper", "dev.openuu.app",
        ])
        self.assertTrue(all(args[args.index("--sign") + 1] == PIN and "--deep" not in args for args in signed))
        self.assertEqual([args[-1] for args in signed if "--entitlements" in args], [str(app)])
        self.assertEqual(sum(any(a.startswith("-R=") and PIN in a for a in args) for args in calls), 4)
        self.assertEqual(calls[-1][1:], ["--verify", "--deep", "--strict", str(app)])


if __name__ == "__main__":
    unittest.main()
