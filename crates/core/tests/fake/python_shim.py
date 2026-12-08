#!/usr/bin/env python3
"""Fake "CLI interpreter" for the account helper, the tunnel's proxy guard and the Drive wrapper
in integration tests.

Invoked exactly like the real one (``<python> -c <loader> <op> [args...]`` for the
helper, ``<python> -P -c <loader> <script> [args...]`` for the others), it installs
fake ``keyring`` / ``google-auth`` / ``requests`` / ``colab_cli`` modules and then
runs the loader, which executes the *real* ``account_helper.py`` read from stdin, or
the real ``proxy_guard.py`` or ``drive_mount.py`` passed in base64. Never resolves the
system's packages (see fake_common).
"""

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import fake_common  # noqa: E402

fake_common.install_fake_modules()

args = sys.argv[1:]
# A ProxyCommand passes `-P` first; the shim's module path does not depend on it.
if args[:1] == ["-P"]:
    args = args[1:]
if len(args) < 2 or args[0] != "-c":
    sys.stderr.write("fake python: only `[-P] -c CODE` is supported\n")
    sys.exit(2)

code = args[1]
# The account helper's loader names the source it compiles, and the operation comes next.
if "account_helper.py" in code and len(args) > 2:
    if args[2] == "serve":
        sys._cpg_helper_op = fake_common.helper_op
    else:
        fake_common.helper_op(args[2], args[3:])
sys.argv = ["-c"] + args[2:]
exec(compile(code, "<string>", "exec"), {"__name__": "__main__"})
