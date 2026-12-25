"""Sign OpenUU inside out. A local certificate pin must never fall back to ad hoc."""
import argparse
import hashlib
import os
from pathlib import Path
import plistlib
import re
import ssl
import subprocess
import tempfile


PIN = Path.home() / ".config/openuu/macos-signing-identity"
APP_ID = "dev.openuu.app"
HELPERS = {
    "openuu-hostd": "dev.openuu.hostd",
    "openuu-bridge-host": "dev.openuu.bridge-host",
    "openuu-helper": "dev.openuu.helper",
}


def signing_identity(pin, requested):
    if pin.is_symlink():
        raise SystemExit("Refusing a symlink for the local signing identity")
    try:
        fingerprint = pin.read_text(encoding="ascii").strip().upper()
    except FileNotFoundError:
        # Keep the existing explicit identity and unsigned-CI build contracts.
        return requested or "-", False
    if not re.fullmatch(r"[0-9A-F]{40}", fingerprint):
        raise SystemExit("Invalid local signing certificate fingerprint")
    if requested and requested.upper() != fingerprint:
        raise SystemExit("OPENUU_SIGN_IDENTITY conflicts with the pinned certificate")
    available = subprocess.check_output(
        ["/usr/bin/security", "find-identity", "-v", "-p", "codesigning"], text=True
    )
    if not re.search(rf'^\s*\d+\)\s+{fingerprint}\s+"', available, re.MULTILINE | re.IGNORECASE):
        raise SystemExit("Pinned signing identity unavailable. Check the login keychain.")
    certificates = subprocess.check_output(["/usr/bin/security", "find-certificate", "-a", "-p"], text=True)
    leaf = next((
        pem for pem in re.findall(r"-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----", certificates, re.DOTALL)
        if hashlib.sha1(ssl.PEM_cert_to_DER_cert(pem)).hexdigest().upper() == fingerprint
    ), None)
    if leaf is None:
        raise SystemExit("Pinned signing certificate could not be exported. Check the login keychain.")
    with tempfile.NamedTemporaryFile("w", suffix=".pem") as file:
        file.write(leaf)
        file.flush()
        # find-identity lists revoked certificates as valid, so ask Apple before signing.
        status = subprocess.run(
            ["/usr/bin/security", "verify-cert", "-c", file.name, "-p", "codeSign", "-R", "ocsp", "-R", "require"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
    if status.returncode:
        raise SystemExit("Pinned signing certificate is revoked, or its status could not be confirmed online.")
    return fingerprint, True


def sign_app(app, entitlements, identity, pinned):
    contents = app / "Contents"
    info = plistlib.loads((contents / "Info.plist").read_bytes())
    if info.get("CFBundleIdentifier") != APP_ID or info.get("CFBundleExecutable") != "openuu":
        raise SystemExit("Expected the main OpenUU application bundle")
    binaries = contents / "MacOS"
    if app.is_symlink() or any(p.is_symlink() for p in contents.rglob("*")) or contents.is_symlink():
        raise SystemExit("Unexpected symlink in the OpenUU bundle")
    if {p.name for p in binaries.iterdir()} != {"openuu", *HELPERS}:
        raise SystemExit("Unexpected OpenUU executable set")
    items = [(binaries / name, identifier) for name, identifier in HELPERS.items()]
    items.append((app, APP_ID))
    for path, identifier in items:
        args = ["/usr/bin/codesign", "--force", "--sign", identity, "--identifier", identifier]
        if path == app and entitlements:
            args.extend(["--entitlements", str(entitlements)])
        subprocess.run([*args, str(path)], check=True)
        verify = ["/usr/bin/codesign", "--verify", "--strict"]
        if pinned:
            # Check the leaf and each stable identifier without overriding Apple's designated requirement.
            verify.append(f'-R=identifier "{identifier}" and anchor apple generic and certificate leaf = H"{identity}"')
        subprocess.run([*verify, str(path)], check=True)
    subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", str(app)], check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true")
    mode.add_argument("--app", type=Path)
    parser.add_argument("--entitlements", type=Path)
    args = parser.parse_args()
    signer, pinned = signing_identity(PIN, os.environ.get("OPENUU_SIGN_IDENTITY"))
    print("Signing mode:", "pinned certificate" if pinned else "ad hoc" if signer == "-" else "explicit certificate", flush=True)
    if args.app:
        sign_app(args.app, args.entitlements, signer, pinned)
