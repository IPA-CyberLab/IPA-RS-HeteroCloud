#!/usr/bin/env python3
"""Keep deployment inventories, local credentials, and private inputs out of public Git."""
import hashlib
from pathlib import Path
import re
import subprocess

PRIVATE_ROOTS = (
    "deploy/environments/",
    "deploy/coder/",
    "docs/incidents/",
    "docs/verification/",
)
PRIVATE_FILE = re.compile(
    r"(?i)(?:^|/)(?:\.key|known_hosts(?:\..*)?|terraform\.tfstate(?:\..*)?|"
    r"deployment-values\.yaml|values\.private\.yaml|[^/]+\.(?:tfvars|tfplan|kubeconfig|p12))$"
)
TOKEN = re.compile(
    rb"(?<![A-Za-z0-9_])(?:gh[pousr]_[A-Za-z0-9]{32,}|github_pat_[A-Za-z0-9_]{60,}|AKIA[A-Z0-9]{16})(?![A-Za-z0-9_])"
)
KEY = re.compile(
    rb"-----BEGIN (?:[A-Z0-9]+ )?PRIVATE KEY-----[\r\n ]+"
    rb"[A-Za-z0-9+/=\r\n]+-----END (?:[A-Z0-9]+ )?PRIVATE KEY-----"
)
TEST_KEYS = ('4dc0bb0d84204308f4e7d19b1ab5b64782768c9189b0d09edf32d98e35103ae7', '9dbbc15633db46252902c52263e09aca011eb5c47a25cd1c1458819c7ed60579')

def main():
    files = subprocess.check_output(["git", "ls-files", "-z"]).split(b"\0")
    findings = 0
    for name in filter(None, files):
        path = Path(name.decode("utf-8", "surrogateescape"))
        if path.as_posix().startswith(PRIVATE_ROOTS) or PRIVATE_FILE.search(path.as_posix()):
            findings += 1
        elif path.is_file() and not path.is_symlink():
            data = path.read_bytes()
            findings += bool(
                TOKEN.search(data)
                or any(hashlib.sha256(match).hexdigest() not in TEST_KEYS for match in KEY.findall(data))
            )
    if findings:
        raise SystemExit(f"Public source check found {findings} private deployment or credential files.")
    print("Public source check passed.")

if __name__ == "__main__":
    main()
