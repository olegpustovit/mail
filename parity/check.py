"""Run mote check against a disposable local DB and identity provider."""

import os
import subprocess
import tempfile
from pathlib import Path

from run import Lab, fresh_database, peers


with fresh_database() as db, tempfile.TemporaryDirectory() as tmp, peers(Path(tmp)) as services:
    lab = Lab(Path(tmp), db, services)
    env = {k: v for k, v in os.environ.items() if not k.startswith("MAIL_")}
    env["APP_DATABASE_URL"] = db
    # Keep mote’s per-launch listener and the disposable database, not Lab’s overrides.
    for key, value in lab.env.items():
        if key.startswith("MAIL_ID_") or key in ("MAIL_BASE_URL", "MAIL_ENCRYPTION_KEY"):
            env[key] = value
    raise SystemExit(subprocess.call([Path.home() / ".cargo/bin/mote", "check"], env=env))
